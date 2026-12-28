//! A Go Live stream's media connection, to the server Discord assigned the
//! stream: sending this account's stream, or receiving someone else's. It's
//! a voice connection of its own (`voice_connection.rs`), identifying with
//! the stream's RTC server and video. Yapfast sends H264 and receives VP8 or
//! H264.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc as channel,
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::{
    congestion::{self, Controller},
    dave::Dave,
    rtp::{self, Assembler, Codec, Packetizer},
    stream::{self, StreamServer},
    voice_connection::{
        Closed, Connection, Identity, Incoming, is_transient_udp_error, lock, receive, recv_udp,
        send_json, send_out, send_udp,
    },
};

/// How often a viewer may ask for a keyframe during hard recovery (`PLI + FIR`).
const KEYFRAME_REQUESTS: Duration = Duration::from_millis(200);
/// Minimum cooldown for soft `PLI`-only recovery during live playback so the
/// first requested IDR (~250-300 ms RTT + encode) lands before asking again,
/// preventing back-to-back keyframe burst cascades.
const SOFT_PLI_COOLDOWN: Duration = Duration::from_millis(450);
/// Delay before issuing the initial NACK on a tiny 1-2 packet gap so normal
/// sub-4 ms UDP reordering resolves without spurious RTX traffic. Larger gaps
/// (`>= 3` packets behind highest) still NACK immediately.
const NACK_REORDER_GRACE: Duration = Duration::from_millis(4);
const MAX_NACK_RETRY: Duration = Duration::from_millis(180);
/// Timer cadence for reorder timeouts and RTT-paced NACK retries.
const REPAIR_TICK: Duration = Duration::from_millis(5);
/// Viewer RTCP REMB ceiling (bit/s) — generous headroom for Nitro 1440p60/4K60
/// streams plus RTX recovery overhead.
const VIEWER_REMB_BPS: u64 = 30_000_000;
/// Synchronous gateway handler duration (e.g. OpenMLS DAVE commit) past which
/// TWCC arrival history is reset so bunched kernel-buffered UDP reads do not
/// look like a network congestion spike.
const LOCAL_STALL_TWCC_RESET: Duration = Duration::from_millis(20);
/// Maximum UDP packets drained per `select!` iteration to absorb large keyframe bursts
/// without starving WebSocket / heartbeat / timer arms.
const MAX_UDP_BURST_PACKETS: usize = 256;
/// Pixel budget advertised in Go Live `op 15` (`pixelCounts`), keeping Discord's
/// SFU on the highest simulcast layer (at least 1080p, up to 4K).
const STREAM_MIN_PIXEL_COUNT: u32 = 1920 * 1080;
const STREAM_MAX_PIXEL_COUNT: u32 = 3840 * 2160;
/// How often to gently re-request `preferred_video` while temporarily on a lower
/// simulcast layer with low packet loss.
const SIMULCAST_UPGRADE_POLL: Duration = Duration::from_secs(3);
/// Receiver-report loss fraction threshold (<5% of 256) before requesting an upgrade.
const SIMULCAST_UPGRADE_MAX_LOSS_FRACTION: u8 = 13;
/// Cadence for RTCP transport-wide congestion control feedback when ID 5 packets arrive.
const TWCC_INTERVAL: Duration = Duration::from_millis(50);
/// Give the sender several keyframe requests before falling back to H264.
const VIDEO_RECOVERY_GRACE: Duration = Duration::from_secs(4);
/// A pause in video traffic restarts the recovery grace period.
const VIDEO_PACKET_GAP: Duration = Duration::from_secs(1);
/// How long the selected simulcast layer must go quiet before switching to
/// another active layer advertised by the streamer in op 12.
const SIMULCAST_SWITCH_GAP: Duration = Duration::from_millis(200);
/// How long the selected video SSRC must go quiet before switching to an
/// active unannounced primary video SSRC.
const UNANNOUNCED_SSRC_SWITCH_GAP: Duration = Duration::from_millis(250);
/// Encoded frames buffered before the pacer drops and requests a keyframe.
const SEND_QUEUE_CAPACITY: usize = 16;
/// Maximum paced RTP packets buffered across frames while sending a large keyframe.
const MAX_PENDING_PACKETS: usize = 384;
/// Leave room for a half-second burst at 60 fps plus decoder and scheduling slack.
const RECEIVE_QUEUE_CAPACITY: usize = 48;
const MAX_RECEIVE_BYTES: usize = 24 << 20;
/// How often a streamer sends an RTCP sender report.
const SENDER_REPORTS: Duration = Duration::from_secs(1);
/// How often a streamer sends an RTCP keepalive even when the shared screen is static.
const STATIC_KEEPALIVE: Duration = Duration::from_secs(5);
/// How often a viewer sends a lightweight UDP keepalive when no video SSRC is active yet.
const VIEWER_UDP_KEEPALIVE: Duration = Duration::from_secs(5);
/// Unsuccessful `op 15` + PLI/FIR cycles while audio flows without video before reconnecting.
const MAX_SINK_REASSERTS: u32 = 3;
/// Interval between startup `op 15` + PLI/FIR pokes before the first video packet arrives.
const STARTUP_SINK_REASSERT_INTERVAL: Duration = Duration::from_secs(3);
/// Unsuccessful startup sink-want cycles with zero video before requesting a fresh `rewatch`.
const MAX_STARTUP_SINK_REASSERTS: u32 = 3;
/// Sustained DAVE video decryption failures before trying an in-place MLS reinit.
const DAVE_REINIT_AFTER: Duration = Duration::from_secs(4);
/// Sustained DAVE video decryption failures before forcing a stream reconnect.
const DAVE_RECONNECT_AFTER: Duration = Duration::from_secs(8);
/// Upper bound on quick local reconnects reusing the same `StreamServer`.
const MAX_LOCAL_RECEIVE_RETRIES: u32 = 2;
/// How often a viewer logs what it received while no picture comes through.
const LOG_EVERY: Duration = Duration::from_secs(5);
/// The most packets resent for one NACK, which can name hundreds.
const RESENDS: usize = 128;
/// The most video SSRCs a watched stream puts frames together for.
const MAX_SSRCS: usize = 4;
/// Maximum higher-quality simulcast candidate layers buffered in parallel
/// while keeping the active layer running.
const MAX_CANDIDATE_LAYERS: usize = 2;
/// How long an upgrade candidate may wait for a usable keyframe before cleanup.
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum RTP payload bytes buffered by one staged upgrade candidate.
const MAX_CANDIDATE_BYTES: usize = 4 << 20;
/// A frame's packets past the first `BURST` go out paced, at
/// [`pacing_rate`]: a 1080p keyframe sent at once can overflow buffers on
/// the way, and fills the uplink's queue.
pub(crate) const BURST: usize = 8;
/// The sender reports the last round trips are measured against, by the
/// time in them a receiver report echoes.
const ECHOED: usize = 4;

/// The bit/s to pace a frame of `bytes` at, sending `fps` frames a second
/// at `target` bit/s: 2.5 times the target, as libwebrtc's pacer, but fast
/// enough to send the frame within two frames' time, so a keyframe doesn't
/// hold the frames after it until the queue before the encoder drops them.
pub(crate) fn pacing_rate(target: u64, bytes: usize, fps: u32) -> u64 {
    let within = bytes as u64 * 8 * u64::from(fps.max(1)) / 2;
    (target * 5 / 2).max(within).max(1)
}

/// When each of a frame's packets is due, from `started`: the first
/// [`BURST`] at once, then the rest at `rate` bit/s.
pub(crate) fn schedule(
    started: Instant,
    packets: Vec<Vec<u8>>,
    rate: u64,
) -> impl Iterator<Item = (Instant, Vec<u8>)> {
    let mut paced = 0u64;
    packets.into_iter().enumerate().map(move |(index, packet)| {
        let due = if index < BURST {
            started
        } else {
            started + Duration::from_micros(paced * 8 * 1_000_000 / rate)
        };
        paced += packet.len() as u64;
        (due, packet)
    })
}

/// The most bit/s a stream of `height` lines may take, as Discord's client
/// decides it: 3.5 Mbit/s up to 720p, 9 Mbit/s above. Op 12 announces it.
pub fn max_bitrate(height: u32) -> u32 {
    if height > 720 { 9_000_000 } else { 3_500_000 }
}

/// Op 5's speaking flags for a stream's sound: shared sound, not a
/// microphone, as Discord's client marks it.
const SOUNDSHARE: u8 = 2;

/// The codec every Yapfast sender can stream in, as every other Go Live
/// sender known to work does. A GPU that encodes AV1 or H265 offers those
/// first.
pub const SEND_CODEC: Codec = Codec::H264;

/// One encoded frame to send, in `codec`, with its time in the 90 kHz clock.
pub struct Frame {
    pub data: Vec<u8>,
    pub codec: Codec,
    pub timestamp: u32,
    pub keyframe: bool,
}

/// One Opus frame of the stream's sound: 20 ms of stereo at 48 kHz, with
/// `timestamp` in samples.
pub struct Sound {
    pub opus: Vec<u8>,
    pub timestamp: u32,
}

/// Queues the stream's sound, from a thread of the sender's own.
#[derive(Clone)]
pub struct SoundSender(mpsc::Sender<Sound>);

impl SoundSender {
    /// Queues a frame of sound, dropping it if the network can't keep up.
    pub fn send(&self, sound: Sound) {
        let _ = self.0.try_send(sound);
    }
}

/// One whole frame received, decrypted and ready to decode.
pub struct ReceivedFrame {
    pub connection: u64,
    pub ssrc: u32,
    pub codec: Codec,
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub timestamp: u32,
    /// Monotonic generation stamped on every queued keyframe so stale pre-IDR
    /// recovery requests from the async decoder thread are ignored once a newer
    /// keyframe has already been queued.
    pub keyframe_gen: u64,
    /// Local monotonic timestamp when this frame finished reassembly/decryption
    /// on the UDP receiver thread, unaffected by decoder/playout queue delay.
    pub received_at: std::time::Instant,
}

/// Snapshot of live incoming stream transport counters for diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TransportStats {
    /// Candidate IDRs that reached a full decoder channel and had to wait.
    pub blocked_promotions: u64,
    pub recovered: u64,
    pub given_up: u64,
    pub late: u64,
    pub asked: u64,
    pub rtt_ms: u32,
    pub jitter_ms: u32,
}

/// Smoothed RTT tracker updated from WebSocket heartbeat ACKs (`op 6`) and
/// actual NACK-to-RTX recovery latencies, sizing NACK retry intervals, reorder
/// repair windows, and soft PLI cooldowns to the live link.
#[derive(Clone, Copy, Debug, Default)]
struct RttTracker {
    srtt: Option<Duration>,
    retry_floor: Duration,
}

impl RttTracker {
    fn observe(&mut self, sample: Duration) {
        let clamped = sample.clamp(Duration::from_millis(5), Duration::from_millis(1000));
        self.srtt = Some(match self.srtt {
            None => clamped,
            Some(prev) => {
                let prev_us = prev.as_micros() as u64;
                let sample_us = clamped.as_micros() as u64;
                Duration::from_micros((prev_us * 7 + sample_us) / 8)
            }
        });
    }

    fn observe_recovery(&mut self, elapsed: Duration, requests: u32) {
        // A retry makes the responding NACK ambiguous. Back off until we
        // get a clean sample, without counting failed attempts as latency.
        if requests == 1 || self.srtt.is_none() {
            self.observe(elapsed);
            self.retry_floor = Duration::ZERO;
        } else {
            self.retry_floor = elapsed.min(MAX_NACK_RETRY);
        }
    }

    fn repair_rtt(&self) -> Option<Duration> {
        self.srtt.map(|rtt| rtt.max(self.retry_floor))
    }

    fn ms(&self) -> u32 {
        self.srtt
            .map_or(0, |d| d.as_millis().min(u128::from(u32::MAX)) as u32)
    }

    fn repair_window(&self) -> Duration {
        self.repair_rtt().map_or(Duration::from_millis(180), |rtt| {
            // Leave room for two round trips, short final retries and timer
            // jitter, without holding a lost packet for three full trips.
            (rtt * 2 + Duration::from_millis(120))
                .clamp(Duration::from_millis(180), Duration::from_millis(460))
        })
    }

    fn startup_repair_window(&self) -> Duration {
        self.repair_window().max(Duration::from_millis(250))
    }

    fn nack_retry(&self) -> Duration {
        self.repair_rtt().map_or(Duration::from_millis(45), |rtt| {
            (rtt + Duration::from_millis(10)).clamp(Duration::from_millis(30), MAX_NACK_RETRY)
        })
    }

    fn nacks(
        &self,
        reorder: &mut rtp::Reorder,
        now: std::time::Instant,
        window: Duration,
    ) -> Vec<u16> {
        let retry_before = window.saturating_sub(self.repair_rtt().unwrap_or_default());
        reorder.take_due_nacks(now, self.nack_retry(), NACK_REORDER_GRACE, retry_before)
    }

    fn soft_pli_cooldown(&self) -> Duration {
        self.srtt.map_or(SOFT_PLI_COOLDOWN, |rtt| {
            (rtt.saturating_mul(3) + Duration::from_millis(300))
                .clamp(SOFT_PLI_COOLDOWN, Duration::from_millis(1000))
        })
    }
}

fn should_accept_generation_request(requested_encoded: u64, current_gen: u64) -> bool {
    requested_encoded > 0 && (requested_encoded - 1) >= current_gen
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Connected,
    Ended(String),
}

type LayerProbe = fn(Codec, &[u8]) -> bool;

struct Shared {
    connection: AtomicU64,
    probe: std::sync::OnceLock<LayerProbe>,
    link: Mutex<Link>,
    /// Sending: the next frame should be a keyframe. Receiving: ask the
    /// streamer for one (hard PLI + FIR and gate assembler until keyframe).
    keyframe: AtomicBool,
    /// Receiving: encoded `keyframe_gen + 1` asking for a soft PLI without
    /// stalling playback (`0` = none). Requests older than `keyframe_gen` are
    /// ignored because a recovery keyframe was already queued.
    soft_keyframe_gen: AtomicU64,
    /// Receiving: encoded `keyframe_gen + 1` asking for a non-gating `PLI + FIR`
    /// nudge when continuous missing-reference recovery outlasts `PliOnly`.
    fir_nudge_gen: AtomicU64,
    /// Receiving: monotonic generation incremented whenever a keyframe is queued.
    keyframe_gen: AtomicU64,
    /// Receiving: approximate number of assembled frames waiting in the channel.
    queued_frames: AtomicU64,
    blocked_promotions: AtomicU64,
    /// Receiving: compact transport diagnostics mirrored for periodic logging.
    recovered_packets: AtomicU64,
    given_up_packets: AtomicU64,
    late_packets: AtomicU64,
    nack_asked: AtomicU64,
    rtt_ms: AtomicU64,
    jitter_ms: AtomicU64,
    frame_rate: AtomicU64,
    size: Mutex<(u32, u32)>,
    /// Sending: the bit/s to encode at, as [`Controller`] decides.
    target: AtomicU64,
    /// Sending: the codecs offered, most wanted first, and whether that
    /// changed since Discord was told. Receiving: the codecs decoded.
    offers: Mutex<Vec<Codec>>,
    offers_changed: AtomicBool,
    /// Sending: the codec Discord chose, in op 4 and then op 14, once it
    /// said.
    chosen: Mutex<Option<Codec>>,
    /// Sending: the video's bytes sent so far, resent ones too, as UDP
    /// payloads; the keyframes viewers asked for; and the packets resent.
    video_bytes: AtomicU64,
    keyframe_requests: AtomicU64,
    resent: AtomicU64,
    /// Receiving: whether the caller reports decoded pictures (`track_decoded`),
    /// how many frames produced a picture (`decoded`), and whether a frame used
    /// an unsupported pixel format such as 10-bit HDR (`unsupported_codec`).
    watch_decoded: AtomicBool,
    decoded: AtomicU64,
    unsupported_codec: AtomicBool,
    /// Receiving telemetry for freeze detection & pipeline recovery.
    video_packets: AtomicU64,
    audio_packets: AtomicU64,
    video_gap_ms: AtomicU64,
    audio_gap_ms: AtomicU64,
    transport_errors: AtomicU64,
    reset_pipeline: AtomicBool,
    paused: AtomicBool,
    fir_seq: AtomicU8,
}

impl Shared {
    fn new(size: (u32, u32)) -> Arc<Self> {
        Arc::new(Self {
            connection: AtomicU64::new(1),
            probe: Default::default(),
            link: Mutex::new(Link::Connecting),
            keyframe: AtomicBool::new(true),
            soft_keyframe_gen: AtomicU64::new(0),
            fir_nudge_gen: AtomicU64::new(0),
            keyframe_gen: AtomicU64::new(0),
            queued_frames: AtomicU64::new(0),
            blocked_promotions: AtomicU64::new(0),
            recovered_packets: AtomicU64::new(0),
            given_up_packets: AtomicU64::new(0),
            late_packets: AtomicU64::new(0),
            nack_asked: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(0),
            jitter_ms: AtomicU64::new(0),
            frame_rate: AtomicU64::new(0),
            size: Mutex::new(size),
            target: AtomicU64::new(congestion::start(max_bitrate(size.1).into())),
            offers: Mutex::new(vec![SEND_CODEC]),
            offers_changed: AtomicBool::new(false),
            chosen: Mutex::new(None),
            video_bytes: AtomicU64::new(0),
            keyframe_requests: AtomicU64::new(0),
            resent: AtomicU64::new(0),
            watch_decoded: AtomicBool::new(false),
            decoded: AtomicU64::new(0),
            unsupported_codec: AtomicBool::new(false),
            video_packets: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            video_gap_ms: AtomicU64::new(0),
            audio_gap_ms: AtomicU64::new(0),
            transport_errors: AtomicU64::new(0),
            reset_pipeline: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            fir_seq: AtomicU8::new(1),
        })
    }
}

#[cfg(windows)]
fn boost_current_thread_priority() {
    const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> isize;
        fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    }
    // SAFETY: `GetCurrentThread` returns the caller's pseudo-handle and
    // `SetThreadPriority` adjusts only the calling media thread.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// Runs a connection on a thread of its own until it ends, recording why.
fn spawn(
    name: &str,
    shared: Arc<Shared>,
    run: impl FnOnce(Arc<Shared>) -> std::pin::Pin<Box<dyn Future<Output = Result<()>>>>
    + Send
    + 'static,
) -> Result<()> {
    let boost = name == "yapfast-stream-receive";
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            #[cfg(windows)]
            if boost {
                boost_current_thread_priority();
            }
            #[cfg(not(windows))]
            let _ = boost;
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(run(shared.clone())));
            let reason = match result {
                Ok(()) => "stopped".to_owned(),
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "the stream connection ended");
                    format!("{error:#}")
                }
            };
            *lock(&shared.link) = Link::Ended(reason);
        })
        .context("could not start the stream connection")?;
    Ok(())
}

/// The user and channel ids a stream key names, as numbers.
fn ids(server: &StreamServer) -> Result<(u64, u64, u64)> {
    let (_, channel, streamer) = stream::parse(&server.stream_key).context("not a stream key")?;
    Ok((
        server.user_id.parse().context("not a user id")?,
        channel.parse().context("not a channel id")?,
        streamer.parse().context("not a user id")?,
    ))
}

/// Sends frames on a thread of its own; dropping it ends the connection.
pub struct StreamSender {
    frames: mpsc::Sender<Frame>,
    sounds: mpsc::Sender<Sound>,
    shared: Arc<Shared>,
}

impl StreamSender {
    /// Connects to `server` and announces `width` by `height` video,
    /// offering to send in `offers`, most wanted first. Discord picks the
    /// first every viewer can decode; see [`Self::codec`].
    pub fn start(
        server: StreamServer,
        width: u32,
        height: u32,
        fps: u32,
        offers: Vec<Codec>,
    ) -> Result<Self> {
        let (user, channel, _) = ids(&server)?;
        let shared = Shared::new((width, height));
        shared.frame_rate.store(fps.into(), Ordering::Relaxed);
        *lock(&shared.offers) = offers;
        // Enough slack to absorb keyframe pacing bursts without cascading drops.
        let (frames, receiver) = mpsc::channel(SEND_QUEUE_CAPACITY);
        // 160 ms of sound.
        let (sounds, heard) = mpsc::channel(8);
        spawn("yapfast-stream-send", shared.clone(), move |shared| {
            Box::pin(
                async move { send(&server, user, channel, fps, &shared, receiver, heard).await },
            )
        })?;
        Ok(Self {
            frames,
            sounds,
            shared,
        })
    }

    /// Where the stream's sound goes.
    pub fn sound(&self) -> SoundSender {
        SoundSender(self.sounds.clone())
    }

    /// Queues a frame. A full queue drops it and asks for a keyframe, so
    /// viewers recover once the network catches up.
    pub fn send(&self, frame: Frame) {
        if self.frames.try_send(frame).is_err() {
            self.shared.keyframe.store(true, Ordering::Relaxed);
        }
    }

    /// Advertise and pace the next frame at the new capture rate.
    pub fn set_frame_rate(&self, fps: u32) {
        self.shared
            .frame_rate
            .store(u64::from(fps.clamp(1, 60)), Ordering::Relaxed);
    }

    pub fn resize(&self, width: u32, height: u32) {
        *lock(&self.shared.size) = (width, height);
    }

    /// Whether the next frame should be a keyframe: at the start, after
    /// dropped frames, or when a viewer asked for one.
    pub fn take_keyframe_request(&self) -> bool {
        self.shared.keyframe.swap(false, Ordering::Relaxed)
    }

    /// The bit/s to encode at: what keeps the uplink's queue short, within
    /// Discord's cap and its server's estimate. See [`congestion`].
    pub fn target(&self) -> u64 {
        self.shared.target.load(Ordering::Relaxed)
    }

    pub fn link(&self) -> Link {
        lock(&self.shared.link).clone()
    }

    /// The codec Discord wants the frames in, once it said. It changes when
    /// a viewer joins who can't decode it, or leaves; frames in another
    /// codec are dropped.
    pub fn codec(&self) -> Option<Codec> {
        let chosen = (*lock(&self.shared.chosen))?;
        let offers = lock(&self.shared.offers);
        // Withdrawn, while Discord hasn't chosen again yet.
        Some(chosen)
            .filter(|chosen| offers.contains(chosen))
            .or(offers.first().copied())
    }

    /// What the stream sent so far, and what viewers asked of it.
    pub fn sent(&self) -> SentSoFar {
        let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
        SentSoFar {
            video_bytes: load(&self.shared.video_bytes),
            keyframe_requests: load(&self.shared.keyframe_requests),
            resent: load(&self.shared.resent),
        }
    }

    /// Stops offering `codec`, which the encoder can't produce any more:
    /// Discord then picks another, which [`Self::codec`] gives.
    pub fn withdraw(&self, codec: Codec) {
        let mut offers = lock(&self.shared.offers);
        if offers.len() > 1 && offers.contains(&codec) {
            offers.retain(|&offered| offered != codec);
            self.shared.offers_changed.store(true, Ordering::Relaxed);
        }
    }
}

/// A stream's video sent since it started, as [`StreamSender::sent`] says:
/// bytes as UDP payloads, resent ones too; keyframes viewers asked for; and
/// packets resent when a viewer reported them lost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SentSoFar {
    pub video_bytes: u64,
    pub keyframe_requests: u64,
    pub resent: u64,
}

struct FrameQueueState {
    frames: VecDeque<ReceivedFrame>,
    bytes: usize,
    capacity: usize,
    woken: bool,
    sender_closed: bool,
    receiver_closed: bool,
}

struct FrameQueue {
    state: Mutex<FrameQueueState>,
    ready: Condvar,
}

/// Wakes [`StreamReceiver::next`] immediately without sending a video frame
/// (used when a hidden watched stream returns to visible and has a cached frame to republish).
#[derive(Clone)]
pub struct FrameWaker {
    queue: Arc<FrameQueue>,
}

impl FrameWaker {
    pub fn wake(&self) {
        let mut guard = lock(&self.queue.state);
        guard.woken = true;
        self.queue.ready.notify_one();
    }
}

struct FrameSender {
    queue: Arc<FrameQueue>,
}

impl FrameSender {
    fn try_send(
        &self,
        frame: ReceivedFrame,
    ) -> std::result::Result<(), channel::TrySendError<ReceivedFrame>> {
        let mut guard = lock(&self.queue.state);
        if guard.receiver_closed {
            return Err(channel::TrySendError::Disconnected(frame));
        }
        if guard.frames.len() >= guard.capacity
            || guard.bytes + frame.data.len() > MAX_RECEIVE_BYTES
        {
            return Err(channel::TrySendError::Full(frame));
        }
        guard.bytes += frame.data.len();
        guard.frames.push_back(frame);
        self.queue.ready.notify_one();
        Ok(())
    }
}

impl Drop for FrameSender {
    fn drop(&mut self) {
        let mut guard = lock(&self.queue.state);
        guard.sender_closed = true;
        self.queue.ready.notify_all();
    }
}

struct FrameReceiver {
    queue: Arc<FrameQueue>,
}

impl FrameReceiver {
    fn recv_timeout(&self, wait: Duration) -> Option<ReceivedFrame> {
        let mut guard = lock(&self.queue.state);
        if let Some(frame) = guard.frames.pop_front() {
            guard.bytes -= frame.data.len();
            guard.woken = false;
            return Some(frame);
        }
        if guard.woken {
            guard.woken = false;
            return None;
        }
        if guard.sender_closed || wait.is_zero() {
            return None;
        }
        let deadline = std::time::Instant::now() + wait;
        loop {
            let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
            let (next_guard, timeout) = self
                .queue
                .ready
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next_guard;
            if let Some(frame) = guard.frames.pop_front() {
                guard.bytes -= frame.data.len();
                guard.woken = false;
                return Some(frame);
            }
            if guard.woken {
                guard.woken = false;
                return None;
            }
            if guard.sender_closed || timeout.timed_out() {
                return None;
            }
        }
    }

    fn waker(&self) -> FrameWaker {
        FrameWaker {
            queue: Arc::clone(&self.queue),
        }
    }
}

impl Drop for FrameReceiver {
    fn drop(&mut self) {
        let mut guard = lock(&self.queue.state);
        guard.receiver_closed = true;
        self.queue.ready.notify_all();
    }
}

fn frame_channel(capacity: usize) -> (FrameSender, FrameReceiver) {
    let queue = Arc::new(FrameQueue {
        state: Mutex::new(FrameQueueState {
            frames: VecDeque::with_capacity(capacity),
            bytes: 0,
            capacity,
            woken: false,
            sender_closed: false,
            receiver_closed: false,
        }),
        ready: Condvar::new(),
    });
    (
        FrameSender {
            queue: Arc::clone(&queue),
        },
        FrameReceiver { queue },
    )
}

/// Receives someone's stream on a thread of its own; dropping it ends the
/// connection.
pub struct StreamReceiver {
    frames: FrameReceiver,
    sounds: Option<channel::Receiver<ReceivedSound>>,
    shared: Arc<Shared>,
    _stop: oneshot::Sender<()>,
}

pub struct ReceivedSound {
    pub ssrc: u32,
    pub sequence: u16,
    pub timestamp: u32,
    pub data: Vec<u8>,
}

/// During an active membership change the streamer's UDP packets can arrive
/// just before the viewer's commit. Give the gateway a short head start so
/// each packet is authenticated once, in order, by the normal receiver.
#[derive(Default)]
pub(crate) struct WatchRotation {
    pending: Option<(u64, Instant)>,
    audio: VecDeque<(Instant, ReceivedSound)>,
}

impl WatchRotation {
    const LIMIT: Duration = Duration::from_millis(120);
    const VIDEO_HOLD: Duration = Duration::from_millis(40);
    const AUDIO_HOLD: Duration = Duration::from_millis(20);
    const MAX_AUDIO: usize = 6;

    pub(crate) fn begin(&mut self, dave: &Dave, now: Instant) {
        if self.pending.is_none()
            && let Some(epoch) = dave.active_epoch()
        {
            self.pending = Some((epoch, now + Self::LIMIT));
        }
    }

    pub(crate) fn sound(&mut self, packet: ReceivedSound, now: Instant) -> Option<ReceivedSound> {
        if self.pending.is_none() {
            return Some(packet);
        }
        let oldest = if self.audio.len() >= Self::MAX_AUDIO {
            self.audio.pop_front().map(|(_, packet)| packet)
        } else {
            None
        };
        self.audio.push_back((now, packet));
        oldest
    }

    pub(crate) fn update(&mut self, dave: &Dave, now: Instant) -> bool {
        let Some((epoch, deadline)) = self.pending else {
            return true;
        };
        let current = dave.active_epoch();
        if current.is_none() {
            *self = Self::default();
            return false;
        }
        if current != Some(epoch) || now >= deadline {
            self.pending = None;
        }
        true
    }

    pub(crate) fn pop_sound(&mut self, now: Instant) -> Option<ReceivedSound> {
        let (arrived, _) = self.audio.front()?;
        if self.pending.is_some() && now.saturating_duration_since(*arrived) < Self::AUDIO_HOLD {
            return None;
        }
        self.audio.pop_front().map(|(_, packet)| packet)
    }

    pub(crate) fn video_hold(&self) -> Duration {
        if self.pending.is_some() {
            Self::VIDEO_HOLD
        } else {
            Duration::ZERO
        }
    }
}

fn deliver_stream_sound(
    dave: &mut Dave,
    sender: u64,
    mut packet: ReceivedSound,
    output: &channel::SyncSender<ReceivedSound>,
) -> bool {
    let Some(data) = dave.decrypt_opus(sender, packet.data) else {
        return false;
    };
    packet.data = data;
    output.try_send(packet).is_ok()
}

impl StreamReceiver {
    /// Watches the stream, telling Discord the viewer decodes `decodes`,
    /// most wanted first.
    pub fn start(server: StreamServer, decodes: Vec<Codec>) -> Result<Self> {
        Self::start_checked(server, decodes, |_, _| true)
    }

    pub fn connection(&self) -> u64 {
        self.shared.connection.load(Ordering::Acquire)
    }

    pub fn start_checked(
        server: StreamServer,
        decodes: Vec<Codec>,
        probe: LayerProbe,
    ) -> Result<Self> {
        let (user, channel, streamer) = ids(&server)?;
        let shared = Shared::new((0, 0));
        let _ = shared.probe.set(probe);
        *lock(&shared.offers) = decodes;
        // Frames waiting to be decoded; cushion reorder release bursts cleanly.
        let (frames, receiver) = frame_channel(RECEIVE_QUEUE_CAPACITY);
        // Opus frames waiting to be played: 640 ms.
        let (sounds, heard) = channel::sync_channel(32);
        let (stop, stopped) = oneshot::channel();
        spawn("yapfast-stream-receive", shared.clone(), move |shared| {
            Box::pin(async move {
                receive_stream(
                    &server,
                    user,
                    channel,
                    streamer,
                    &shared,
                    (frames, sounds),
                    stopped,
                )
                .await
            })
        })?;
        Ok(Self {
            frames: receiver,
            sounds: Some(heard),
            shared,
            _stop: stop,
        })
    }

    /// Returns a waker that unblocks [`Self::next`] early without queuing a frame.
    pub fn wake_handle(&self) -> FrameWaker {
        self.frames.waker()
    }

    /// The next whole frame, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Option<ReceivedFrame> {
        let frame = self.frames.recv_timeout(wait)?;
        let _ = self
            .shared
            .queued_frames
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(1))
            });
        Some(frame)
    }

    /// Approximate count of decrypted frames currently buffered waiting for decode.
    pub fn pending_frames(&self) -> usize {
        self.shared.queued_frames.load(Ordering::Relaxed) as usize
    }

    /// Snapshot of incoming RTP repair/RTT counters for periodic status logs.
    pub fn transport_stats(&self) -> TransportStats {
        TransportStats {
            blocked_promotions: self.shared.blocked_promotions.load(Ordering::Relaxed),
            recovered: self.shared.recovered_packets.load(Ordering::Relaxed),
            given_up: self.shared.given_up_packets.load(Ordering::Relaxed),
            late: self.shared.late_packets.load(Ordering::Relaxed),
            asked: self.shared.nack_asked.load(Ordering::Relaxed),
            rtt_ms: self.shared.rtt_ms.load(Ordering::Relaxed) as u32,
            jitter_ms: self.shared.jitter_ms.load(Ordering::Relaxed) as u32,
        }
    }

    /// The stream's sound, decrypted Opus frames, for a player of its own.
    /// It ends with the connection.
    pub fn take_sounds(&mut self) -> Option<channel::Receiver<ReceivedSound>> {
        self.sounds.take()
    }

    /// Asks the streamer for a keyframe, as after a frame that wouldn't decode.
    pub fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    /// Requests a gentle PLI-only keyframe without gating the RTP assembler,
    /// so playback continues uninterrupted if subsequent frames still decode.
    pub fn request_soft_keyframe(&self) {
        let current = self.shared.keyframe_gen.load(Ordering::Acquire);
        self.request_soft_keyframe_for(current);
    }

    /// Like [`Self::request_soft_keyframe`], tagged with the `keyframe_gen` of
    /// the frame that triggered it so pre-IDR frames decoded after a newer IDR
    /// arrived cannot trigger a redundant follow-up PLI.
    pub fn request_soft_keyframe_for(&self, keyframe_gen: u64) {
        self.shared
            .soft_keyframe_gen
            .fetch_max(keyframe_gen.saturating_add(1), Ordering::Release);
    }

    /// Requests a non-gating `PLI + FIR` nudge when `PliOnly` fails to refresh
    /// a stubborn encoder during sustained continuity-recovered playback.
    pub fn request_fir_nudge_for(&self, keyframe_gen: u64) {
        self.shared
            .fir_nudge_gen
            .fetch_max(keyframe_gen.saturating_add(1), Ordering::Release);
    }

    /// Measures startup stalls against decoded pictures. The caller handles
    /// recovery after it has displayed a picture.
    pub fn track_decoded(&self) {
        self.shared.watch_decoded.store(true, Ordering::Relaxed);
    }

    /// Marks that a received frame decoded into a displayable picture.
    pub fn note_decoded(&self) {
        self.shared.decoded.fetch_add(1, Ordering::Relaxed);
    }

    /// Withdraws AV1/H265 immediately when the stream sends a profile or bit
    /// depth (such as 10-bit Main 10 HDR) that this viewer cannot render.
    pub fn reject_codec(&self) {
        self.shared.unsupported_codec.store(true, Ordering::Relaxed);
    }

    /// Returns `(media_video_packets, audio_packets, transport_errors)` for freeze detection.
    pub fn telemetry(&self) -> (u64, u64, u64) {
        (
            self.shared.video_packets.load(Ordering::Relaxed),
            self.shared.audio_packets.load(Ordering::Relaxed),
            self.shared.transport_errors.load(Ordering::Relaxed),
        )
    }

    /// Longest gaps between primary video and audio packets since the last sample.
    pub fn take_receive_gaps_ms(&self) -> (u64, u64) {
        (
            self.shared.video_gap_ms.swap(0, Ordering::Relaxed),
            self.shared.audio_gap_ms.swap(0, Ordering::Relaxed),
        )
    }

    /// Clears stale RTP reorder/assembler state for all codecs, re-asserts
    /// media sink wants, and requests a fresh keyframe via PLI + FIR.
    pub fn reset_video_pipeline(&self) {
        self.shared.reset_pipeline.store(true, Ordering::Relaxed);
        self.shared.keyframe.store(true, Ordering::Relaxed);
    }

    /// Records whether Discord currently marks the watched stream as paused.
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    pub fn link(&self) -> Link {
        lock(&self.shared.link).clone()
    }
}

pub(crate) fn video_attributes(
    ssrc: u32,
    video: u32,
    rtx: u32,
    (width, height): (u32, u32),
    fps: u32,
) -> Value {
    json!({
        "audio_ssrc": ssrc,
        "video_ssrc": video,
        "rtx_ssrc": rtx,
        "streams": [{
            "type": "video",
            "rid": rtp::STREAM_RID,
            "ssrc": video,
            "active": true,
            "quality": 100,
            "rtx_ssrc": rtx,
            "max_bitrate": max_bitrate(height),
            "max_framerate": fps,
            "max_resolution": {"type": "fixed", "width": width, "height": height},
        }],
    })
}

/// Which way the video goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Send,
    Receive,
}

/// Connects to a stream's server: identifying with its RTC server and a
/// screen, and offering the codecs `role` needs.
/// Select protocol's codecs for a sender: Opus, then each of `offers` by
/// priority, and `withdrawn` ones it can't encode any more. A sender
/// decodes nothing of its own stream.
fn send_codecs(offers: &[Codec], withdrawn: &[Codec]) -> Value {
    let video = offers
        .iter()
        .map(|&codec| (codec, true))
        .chain(withdrawn.iter().map(|&codec| (codec, false)));
    codecs(video.map(|(codec, encode)| (codec, encode, matches!(codec, Codec::Vp8 | Codec::H264))))
}

/// Select protocol's codecs for a viewer: Opus, then each of `decodes` by
/// priority, to decode only.
fn receive_codecs(decodes: &[Codec]) -> Value {
    codecs(decodes.iter().map(|&codec| (codec, false, true)))
}

/// Opus, then each video codec with whether it's encoded and decoded, most
/// wanted first.
fn codecs(video: impl Iterator<Item = (Codec, bool, bool)>) -> Value {
    let mut codecs =
        vec![json!({"name": "opus", "type": "audio", "priority": 1000, "payload_type": rtp::OPUS})];
    for (index, (codec, encode, decode)) in video.enumerate() {
        let (payload_type, rtx_payload_type) = codec.payload_types();
        codecs.push(json!({
            "name": codec.name(), "type": "video", "priority": 1000 * (index + 1),
            "payload_type": payload_type, "rtx_payload_type": rtx_payload_type,
            "encode": encode, "decode": decode,
        }));
    }
    Value::Array(codecs)
}

async fn open(
    server: &StreamServer,
    user: u64,
    channel: u64,
    role: Role,
    shared: &Shared,
) -> Result<Connection> {
    // Discord made a stream's DAVE group id just before its RTC server id,
    // in the one stream seen so far; Dave moves to the id the voice server
    // uses if this guess is wrong.
    let group = server
        .rtc_server_id
        .parse::<u64>()
        .map_or(channel, |id| id.saturating_sub(1));
    let identity = Identity {
        endpoint: server.endpoint.clone(),
        server_id: server.rtc_server_id.clone(),
        user_id: server.user_id.clone(),
        session_id: server.session_id.clone(),
        token: server.token.clone(),
        streams: json!([{"type": "screen", "rid": rtp::STREAM_RID, "quality": 100}]),
        user,
        group,
    };
    // Yapfast encodes in what it offers, and decodes what it was given.
    let codecs = match role {
        Role::Send => send_codecs(&lock(&shared.offers), &[]),
        Role::Receive => receive_codecs(&lock(&shared.offers)),
    };
    let streamer: Vec<u64> = stream::parse(&server.stream_key)
        .and_then(|(_, _, streamer)| streamer.parse().ok())
        .into_iter()
        .collect();
    let connection = Connection::open(&identity, codecs, &streamer).await?;
    tracing::info!(target: "yapfast_stream", worker_pid = std::process::id(), "connected to a Discord stream");
    Ok(connection)
}

async fn send(
    server: &StreamServer,
    user: u64,
    channel: u64,
    fps: u32,
    shared: &Shared,
    mut frames: mpsc::Receiver<Frame>,
    mut sounds: mpsc::Receiver<Sound>,
) -> Result<()> {
    let mut failures = 0u32;
    loop {
        let started = Instant::now();
        match send_once(server, user, channel, fps, shared, &mut frames, &mut sounds).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                if frames.is_closed() {
                    return Ok(());
                }
                if stream_session_ended(&error) {
                    return Err(error);
                }
                if started.elapsed() >= Duration::from_secs(30) {
                    failures = 0;
                }
                failures += 1;
                if failures > 4 {
                    return Err(error);
                }
                tracing::warn!(attempt = failures, error = %error, "stream connection dropped; reconnecting");
                *lock(&shared.link) = Link::Connecting;
                shared.keyframe.store(true, Ordering::Relaxed);
                let backoff = match failures {
                    1 => 500,
                    2 => 1000,
                    3 => 2000,
                    _ => 3000,
                };
                tokio::time::sleep(Duration::from_millis(backoff)).await;
                if frames.is_closed() {
                    return Ok(());
                }
                // Discard the backlog once. The capture thread can keep adding
                // packets, including the next keyframe, while we reconnect.
                for _ in 0..frames.len() {
                    let _ = frames.try_recv();
                }
                for _ in 0..sounds.len() {
                    let _ = sounds.try_recv();
                }
            }
        }
    }
}

#[derive(Debug)]
struct StartupVideoTimeout;

impl std::fmt::Display for StartupVideoTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stream video never started arriving after connect")
    }
}

impl std::error::Error for StartupVideoTimeout {}

fn should_reassert_startup_sink(
    paused: bool,
    decoded_picture: bool,
    has_video: bool,
    since_sink_wants: Duration,
) -> bool {
    !paused && !decoded_picture && !has_video && since_sink_wants >= STARTUP_SINK_REASSERT_INTERVAL
}

fn should_reassert_active_media_sink(
    paused: bool,
    media_active: bool,
    decoded_picture: bool,
    recovering: bool,
    video_silent: bool,
    since_sink_wants: Duration,
) -> bool {
    !paused
        && media_active
        && (!decoded_picture || recovering)
        && video_silent
        && since_sink_wants >= Duration::from_secs(5)
}

fn stream_session_ended(error: &anyhow::Error) -> bool {
    error.is::<StartupVideoTimeout>()
        || matches!(
            error
                .downcast_ref::<Closed>()
                .and_then(|closed| closed.code),
            Some(4006 | 4009 | 4014 | 4022)
        )
}

async fn send_once(
    server: &StreamServer,
    user: u64,
    channel: u64,
    fps: u32,
    shared: &Shared,
    frames: &mut mpsc::Receiver<Frame>,
    sounds: &mut mpsc::Receiver<Sound>,
) -> Result<()> {
    let mut connection = open(server, user, channel, Role::Send, shared).await?;
    let (ssrc, video, rtx) = (connection.ssrc, connection.video, connection.rtx);
    let mut fps = match shared.frame_rate.load(Ordering::Relaxed) as u32 {
        0 => fps,
        n => n.clamp(1, 60),
    };
    let mut size = *lock(&shared.size);
    let mut pacing = Controller::new(max_bitrate(size.1).into());
    shared.target.store(pacing.target(), Ordering::Relaxed);
    // When the last video sender reports went out, by the time in them.
    let mut echoed = [(0u32, std::time::Instant::now()); ECHOED];
    let mut reports_sent = 0usize;
    send_json(
        &mut connection.ws,
        12,
        video_attributes(ssrc, video, rtx, size, fps),
    )
    .await?;
    send_json(
        &mut connection.ws,
        5,
        json!({"speaking": SOUNDSHARE, "delay": 0, "ssrc": ssrc}),
    )
    .await?;
    *lock(&shared.link) = Link::Connected;
    shared.keyframe.store(true, Ordering::Relaxed);

    // Discord's choice, or the first offered while it hasn't said.
    let offered = lock(&shared.offers).clone();
    let chosen = connection.codec.unwrap_or(offered[0]);
    if !offered.contains(&chosen) {
        bail!("Discord asked for {chosen:?} video, and Yapfast offered {offered:?}");
    }
    *lock(&shared.chosen) = Some(chosen);
    tracing::info!(codec = ?chosen, ?offered, "Discord chose the stream's codec");
    let mut withdrawn: Vec<Codec> = vec![];
    let mut packetizer = Packetizer::new(video, chosen);
    let mut history = rtp::History::default();
    let interval = connection.interval;
    let mut heartbeat = tokio::time::interval_at(Instant::now() + interval, interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut datagram = vec![0u8; 1500];
    let mut outbound_media_confirmed = false;
    // For RTCP sender reports: packets and payload bytes sent so far.
    let (mut packets, mut octets) = (0u32, 0u32);
    let mut reported = Instant::now() - SENDER_REPORTS;
    // For the log: whether frames went out encrypted, and what came back.
    let mut encrypted = None;
    let mut sent = Sent::default();
    let mut log = tokio::time::interval_at(Instant::now() + LOG_EVERY, LOG_EVERY);
    let mut keepalive =
        tokio::time::interval_at(Instant::now() + STATIC_KEEPALIVE, STATIC_KEEPALIVE);
    // The sound's RTP numbering and sender report counts, on the audio SSRC.
    let mut sound_sequence: u16 = rand::random();
    let (mut sound_packets, mut sound_octets) = (0u32, 0u32);
    let mut sound_reported = Instant::now() - SENDER_REPORTS;
    // The packets of the frame going out, each with when it's due, and its
    // RTP timestamp. They go out from their own branch, so receiver reports
    // are timed as they come, and the next frame waits until they're out.
    let mut pending: VecDeque<(Instant, Vec<u8>)> = VecDeque::new();
    let mut pending_timestamp = 0u32;
    loop {
        let ack_deadline = connection.ack_deadline();
        tokio::select! {
            _ = tokio::time::sleep_until(ack_deadline.unwrap_or_else(Instant::now)), if ack_deadline.is_some() => {
                connection.check_heartbeat_ack()?;
            }
            frame = frames.recv(), if pending.len() < MAX_PENDING_PACKETS => {
                let Some(frame) = frame else {
                    let _ = connection.ws.close(None).await;
                    return Ok(());
                };
                let wanted = *lock(&shared.size);
                let rate=(shared.frame_rate.load(Ordering::Relaxed) as u32).clamp(1,60);
                if wanted != size || rate!=fps {
                    fps=rate;
                    size = wanted;
                    send_json(&mut connection.ws, 12, video_attributes(ssrc, video, rtx, size, fps)).await?;
                    if let Some(reason) = pacing.set_cap(max_bitrate(size.1).into()) {
                        retarget(shared, &pacing, reason, None);
                    }
                }
                let encrypting = connection.dave.encrypting();
                if encrypted != Some(encrypting) {
                    encrypted = Some(encrypting);
                    tracing::info!(
                        end_to_end = encrypting,
                        dave = connection.dave.status(),
                        "sending stream frames"
                    );
                }
                if shared.offers_changed.swap(false, Ordering::Relaxed) {
                    let offers = lock(&shared.offers).clone();
                    withdrawn = offered.iter().copied().filter(|codec| !offers.contains(codec)).collect();
                    tracing::info!(?offers, ?withdrawn, "offering fewer codecs");
                    send_json(&mut connection.ws, 14, json!({"codecs": send_codecs(&offers, &withdrawn)})).await?;
                }
                // Frames encoded before the encoder followed Discord's choice.
                if Some(frame.codec) != *lock(&shared.chosen) {
                    continue;
                }
                packetizer.set_codec(frame.codec);
                let Some(payload) = connection.dave.encrypt(frame.codec, &frame.data) else {
                    continue;
                };
                sent.frames += 1;
                sent.keyframes += u32::from(frame.keyframe);
                let packets_of_frame = packetizer.packets(&payload, frame.timestamp, frame.keyframe);
                let bytes: usize = packets_of_frame.iter().map(Vec::len).sum();
                let rate = pacing_rate(pacing.target(), bytes, fps);
                let now = Instant::now();
                let start_at = pending.back().map_or(now, |&(due, _)| due.max(now));
                pending.extend(schedule(start_at, packets_of_frame, rate));
                pending_timestamp = frame.timestamp;
            }
            _ = tokio::time::sleep_until(pending.front().map_or_else(Instant::now, |&(due, _)| due)), if !pending.is_empty() => {
                let now = Instant::now();
                while pending.front().is_some_and(|&(due, _)| due <= now)
                    && let Some((_, mut packet)) = pending.pop_front()
                {
                    history.remember(&packet);
                    let clear = rtp::rtp_clear_len(&packet).unwrap_or(packet.len());
                    packets = packets.wrapping_add(1);
                    octets = octets.wrapping_add((packet.len() - clear) as u32);
                    connection.transport.seal(&mut packet, clear)?;
                    send_udp(&connection.udp, &packet).await?;
                    if !outbound_media_confirmed {
                        outbound_media_confirmed = true;
                        crate::connectivity::note_media_flow(true, false);
                    }
                    shared.video_bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
                    pacing.sent(std::time::Instant::now(), packet.len());
                }
                if pending.is_empty() && reported.elapsed() >= SENDER_REPORTS {
                    reported = Instant::now();
                    let mut report = rtp::sender_report(
                        video,
                        std::time::SystemTime::now(),
                        pending_timestamp,
                        packets,
                        octets,
                    );
                    if let Some(&(_, middle)) = rtp::sender_reports(&report).first() {
                        echoed[reports_sent % ECHOED] = (middle, std::time::Instant::now());
                        reports_sent += 1;
                    }
                    connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &report).await?;
                }
            }
            _ = heartbeat.tick() => connection.heartbeat().await?,
            _ = keepalive.tick() => {
                // Keep UDP NAT bindings & SFU session alive even when the captured screen is static.
                if pending.is_empty() && reported.elapsed() >= STATIC_KEEPALIVE {
                    reported = Instant::now();
                    let mut report = rtp::sender_report(
                        video,
                        std::time::SystemTime::now(),
                        pending_timestamp,
                        packets,
                        octets,
                    );
                    if let Some(&(_, middle)) = rtp::sender_reports(&report).first() {
                        echoed[reports_sent % ECHOED] = (middle, std::time::Instant::now());
                        reports_sent += 1;
                    }
                    connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &report).await?;
                }
            }
            message = receive(&mut connection.ws, &mut connection.seq) => {
                // Not heartbeat acks, nor the keys in the ready message and
                // session description.
                if let Some((op, data)) = connection.handle(message?).await?
                    && !matches!(op, 2 | 4 | 6)
                {
                    tracing::debug!(op, "the stream server said");
                    // Session update: a viewer can't decode the codec, or the
                    // one who couldn't left.
                    if op == 14
                        && let Some(codec) = data["video_codec"].as_str().and_then(Codec::from_name)
                    {
                        if offered.contains(&codec) && !withdrawn.contains(&codec) {
                            tracing::info!(?codec, "Discord switched the stream's codec");
                            *lock(&shared.chosen) = Some(codec);
                            shared.keyframe.store(true, Ordering::Relaxed);
                        } else {
                            tracing::warn!(?codec, "Discord asked for a codec Yapfast didn't offer");
                        }
                    }
                    // Tell whoever connected about the video again, in case
                    // the server doesn't pass it on to late viewers.
                    if op == 11 {
                        send_json(&mut connection.ws, 12, video_attributes(ssrc, video, rtx, size, fps)).await?;
                        send_json(&mut connection.ws, 5, json!({"speaking": SOUNDSHARE, "delay": 0, "ssrc": ssrc})).await?;
                    }
                }
            }
            Some(sound) = sounds.recv() => {
                let Some(payload) = connection.dave.encrypt_opus(&sound.opus) else {
                    continue;
                };
                let mut packet =
                    rtp::opus_packet(ssrc, sound_sequence, sound.timestamp, sound_packets == 0, &payload);
                sound_sequence = sound_sequence.wrapping_add(1);
                sound_packets = sound_packets.wrapping_add(1);
                sound_octets = sound_octets.wrapping_add(payload.len() as u32);
                let clear = rtp::rtp_clear_len(&packet).unwrap_or(packet.len());
                connection.transport.seal(&mut packet, clear)?;
                send_udp(&connection.udp, &packet).await?;
                sent.sounds += 1;
                if sound_reported.elapsed() >= SENDER_REPORTS {
                    sound_reported = Instant::now();
                    let mut report = rtp::sender_report(
                        ssrc,
                        std::time::SystemTime::now(),
                        sound.timestamp,
                        sound_packets,
                        sound_octets,
                    );
                    connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &report).await?;
                }
            }
            received = recv_udp(&connection.udp, &mut datagram) => {
                let packet = &datagram[..received?];
                if !rtp::is_rtcp(packet) {
                    sent.rtp_back += 1;
                    continue;
                }
                let Some(rtcp) = connection.transport.open(packet, rtp::RTCP_CLEAR) else {
                    sent.unopened += 1;
                    continue;
                };
                for (kind, said) in rtp::rtcp_kinds(&rtcp) {
                    *sent.rtcp.entry(kind.clone()).or_default() += 1;
                    if !said.is_empty() {
                        sent.said.insert(kind, said);
                    }
                }
                if rtp::wants_keyframe(&rtcp) {
                    sent.requests += 1;
                    shared.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    shared.keyframe.store(true, Ordering::Relaxed);
                }
                if let Some(estimate) = rtp::bandwidth_estimate(&rtcp, video)
                    && let Some(reason) = pacing.set_estimate(estimate)
                {
                    retarget(shared, &pacing, reason, None);
                }
                if let Some(reception) = rtp::reception(&rtcp, video) {
                    let now = std::time::Instant::now();
                    let trip = echoed
                        .iter()
                        .find(|&&(middle, _)| reception.last_report != 0 && middle == reception.last_report)
                        .and_then(|&(_, sent)| rtp::round_trip(sent, now, reception.delay));
                    if let Some(trip) = trip {
                        sent.round_trip_ms = Some(trip.as_millis() as u32);
                    }
                    if let Some(reason) = pacing.report(now, trip, &reception) {
                        retarget(shared, &pacing, reason, Some((trip, reception.fraction_lost)));
                    }
                }
                for lost in rtp::nacked(&rtcp, video).into_iter().take(RESENDS) {
                    let Some(mut again) = history.get(lost).and_then(|original| packetizer.retransmit(original, rtx)) else {
                        sent.too_late += 1;
                        continue;
                    };
                    let clear = rtp::rtp_clear_len(&again).unwrap_or(again.len());
                    connection.transport.seal(&mut again, clear)?;
                    send_udp(&connection.udp, &again).await?;
                    shared.video_bytes.fetch_add(again.len() as u64, Ordering::Relaxed);
                    pacing.sent(std::time::Instant::now(), again.len());
                    shared.resent.fetch_add(1, Ordering::Relaxed);
                    sent.resent += 1;
                }
            }
            _ = log.tick() => {
                let target_kbps = pacing.target() / 1000;
                let sending_kbps = pacing.sending(std::time::Instant::now()).map(|sending| sending / 1000);
                let received_kbps = pacing.received().map(|received| received / 1000);
                tracing::debug!(?sent, packets, octets, target_kbps, sending_kbps, received_kbps, "stream sent");
                sent = Sent::default();
            }
        }
    }
}

/// Hands the encoder the controller's new target, and logs why it changed,
/// with what the receiver report that changed it said: the round trip it
/// measured, and the packets lost out of 256.
fn retarget(
    shared: &Shared,
    pacing: &Controller,
    reason: congestion::Reason,
    report: Option<(Option<Duration>, u8)>,
) {
    shared.target.store(pacing.target(), Ordering::Relaxed);
    tracing::debug!(
        kbps = pacing.target() / 1000,
        %reason,
        round_trip_ms = report.and_then(|(trip, _)| trip).map(|trip| trip.as_millis() as u64),
        lowest_ms = pacing.baseline().map(|trip| trip.as_millis() as u64),
        lost = report.map(|(_, lost)| lost),
        "changing the stream's bitrate"
    );
}

/// What a streamer sent and heard back since it last logged.
#[derive(Debug, Default)]
struct Sent {
    frames: u32,
    keyframes: u32,
    /// Opus frames of the stream's sound.
    sounds: u32,
    /// RTCP by packet type and feedback format, as `type/format`.
    rtcp: std::collections::BTreeMap<String, u32>,
    /// What the last of each kind said.
    said: std::collections::BTreeMap<String, String>,
    /// Keyframe requests among them.
    requests: u32,
    /// Packets resent when a viewer reported them lost, and those already
    /// gone from the history.
    resent: u32,
    too_late: u32,
    /// RTCP that wouldn't decrypt.
    unopened: u32,
    /// RTP, which a streamer isn't sent.
    rtp_back: u32,
    /// The last round trip a receiver report measured.
    round_trip_ms: Option<u32>,
}

/// What the server said about the streamer's video.
#[derive(Default)]
struct Streamer {
    user: Option<u64>,
    video: Option<u32>,
    /// Active layer with the highest announced `quality` from op 12, kept separate
    /// from `video` so dropping temporarily to a lower layer never gets stuck there.
    preferred_video: Option<u32>,
    rtx: Option<u32>,
    /// Active `(media_ssrc, rtx_ssrc, quality)` layers announced for this streamer in op 12.
    layers: Vec<(u32, Option<u32>, u64)>,
    codec: Option<Codec>,
    pixel_budget: Option<u32>,
}

impl Streamer {
    fn rtx_media(&self, packet: &rtp::Packet<'_>) -> Option<u32> {
        if Some(packet.ssrc) == self.rtx {
            return self.video;
        }
        if let Some(&(media, _, _)) = self
            .layers
            .iter()
            .find(|&&(_, rtx, _)| rtx == Some(packet.ssrc))
        {
            return Some(media);
        }
        if self.rtx.is_none()
            && self.video.is_some()
            && [Codec::Vp8, Codec::H264, Codec::H265, Codec::Av1]
                .into_iter()
                .any(|codec| codec.payload_types().1 == packet.payload_type)
        {
            return self.video;
        }
        None
    }

    #[cfg(test)]
    fn retransmission(&self, packet: &rtp::Packet<'_>) -> bool {
        self.rtx_media(packet).is_some()
    }

    fn is_layer(&self, ssrc: u32) -> bool {
        self.layers.iter().any(|&(media, _, _)| media == ssrc)
    }

    fn layer_quality(&self, ssrc: u32) -> Option<u64> {
        self.layers
            .iter()
            .find(|&&(media, _, _)| media == ssrc)
            .map(|&(_, _, quality)| quality)
    }

    fn is_higher_quality_layer(&self, ssrc: u32) -> bool {
        let Some(candidate) = self.layer_quality(ssrc) else {
            return false;
        };
        let current = self.video.and_then(|v| self.layer_quality(v)).unwrap_or(0);
        candidate > current
    }

    fn is_degraded_layer(&self) -> bool {
        let (Some(current), Some(preferred)) = (self.video, self.preferred_video) else {
            return false;
        };
        if current == preferred {
            return false;
        }
        let current_q = self.layer_quality(current).unwrap_or(0);
        let preferred_q = self.layer_quality(preferred).unwrap_or(0);
        current_q < preferred_q
    }

    fn pixel_budget(&self) -> u32 {
        self.pixel_budget
            .unwrap_or(STREAM_MAX_PIXEL_COUNT)
            .clamp(STREAM_MIN_PIXEL_COUNT, STREAM_MAX_PIXEL_COUNT)
    }

    fn select_layer(&mut self, ssrc: u32) {
        self.video = Some(ssrc);
        self.rtx = self
            .layers
            .iter()
            .find(|&&(media, _, _)| media == ssrc)
            .and_then(|&(_, rtx, _)| rtx);
    }

    fn media_sink_wants(&self) -> Value {
        let mut wants = serde_json::Map::new();
        wants.insert("any".into(), json!(100));
        if let Some(video) = self.preferred_video.or(self.video) {
            wants.insert(video.to_string(), json!(100));
            let mut pixels = serde_json::Map::new();
            pixels.insert(video.to_string(), json!(self.pixel_budget()));
            wants.insert("pixelCounts".into(), Value::Object(pixels));
        }
        Value::Object(wants)
    }

    /// Temporarily sets known video SSRCs to quality 0 while keeping `any: 100`
    /// so stream audio stays uninterrupted during a Stage 2 SFU resubscribe.
    fn video_unsubscribe_wants(&self) -> Option<Value> {
        let mut wants = serde_json::Map::new();
        wants.insert("any".into(), json!(100));
        let mut saw_video = false;
        for ssrc in self
            .preferred_video
            .into_iter()
            .chain(self.video)
            .chain(self.layers.iter().map(|&(media, _, _)| media))
        {
            wants.insert(ssrc.to_string(), json!(0));
            saw_video = true;
        }
        saw_video.then_some(Value::Object(wants))
    }

    fn learn(&mut self, op: u64, data: &Value) {
        match op {
            // Video: the streamer's SSRCs.
            12 => {
                if let Some(expected) = self.user
                    && let Some(announced) = data["user_id"]
                        .as_str()
                        .and_then(|id| id.parse::<u64>().ok())
                    && announced != expected
                {
                    return;
                }
                let ssrc = |value: &Value| {
                    value
                        .as_u64()
                        .filter(|&ssrc| ssrc != 0)
                        .map(|ssrc| ssrc as u32)
                };
                let mut video = ssrc(&data["video_ssrc"]);
                let mut rtx = ssrc(&data["rtx_ssrc"]);
                if let Some(streams) = data["streams"].as_array() {
                    let active_layers: Vec<(u32, Option<u32>, u64, &Value)> = streams
                        .iter()
                        .filter_map(|stream| {
                            let media = ssrc(&stream["ssrc"])?;
                            let kind = stream["type"].as_str()?;
                            let quality = stream["quality"].as_u64().unwrap_or(0);
                            (matches!(kind, "video" | "screen") && stream["active"] != false)
                                .then_some((media, ssrc(&stream["rtx_ssrc"]), quality, stream))
                        })
                        .collect();
                    let offered =
                        active_layers
                            .iter()
                            .copied()
                            .max_by_key(|(media, _, quality, stream)| {
                                (
                                    stream["active"] == true,
                                    *quality,
                                    Some(*media) == video,
                                    Some(*media) == self.video,
                                )
                            });
                    if let Some((media, layer_rtx, _, offered_stream)) = offered {
                        let top_video = video;
                        let top_rtx = rtx;
                        self.layers = active_layers
                            .iter()
                            .map(|&(layer_media, announced_rtx, quality, _)| {
                                let resolved_rtx = announced_rtx.or_else(|| {
                                    (Some(layer_media) == top_video)
                                        .then_some(top_rtx)
                                        .flatten()
                                });
                                (layer_media, resolved_rtx, quality)
                            })
                            .collect();
                        if let (Some(w), Some(h)) = (
                            offered_stream["max_resolution"]["width"]
                                .as_u64()
                                .filter(|&v| v > 0),
                            offered_stream["max_resolution"]["height"]
                                .as_u64()
                                .filter(|&v| v > 0),
                        ) {
                            let pixels = w.saturating_mul(h).min(u64::from(u32::MAX)) as u32;
                            self.pixel_budget =
                                Some(pixels.clamp(STREAM_MIN_PIXEL_COUNT, STREAM_MAX_PIXEL_COUNT));
                        }
                        self.preferred_video = Some(media);
                        // Keep decoding the currently received layer if it is still active;
                        // upgrading to `preferred_video` happens immediately once its packets arrive.
                        if let Some(current) = self.video
                            && self.is_layer(current)
                        {
                            self.select_layer(current);
                            return;
                        }
                        if Some(media) != video {
                            rtx = None;
                        }
                        video = Some(media);
                        rtx = layer_rtx.or(rtx);
                    } else if streams
                        .iter()
                        .any(|stream| stream["active"] == false && ssrc(&stream["ssrc"]) == video)
                    {
                        // The top-level SSRC can name a paused layer.
                        return;
                    }
                } else if let Some(media) = video {
                    self.layers = vec![(media, rtx, 100)];
                    self.preferred_video = Some(media);
                }
                if video.is_some() && video != self.video {
                    self.rtx = None;
                }
                self.video = video.or(self.video);
                self.preferred_video = self.preferred_video.or(self.video);
                self.rtx = rtx.or(self.rtx);
            }
            // Session update: the codec may change.
            14 => {
                if let Some(codec) = data["video_codec"].as_str().and_then(Codec::from_name) {
                    self.codec = Some(codec);
                }
            }
            _ => {}
        }
    }

    /// The codec of a packet, by its payload type or, from the streamer's
    /// video SSRC, by what Discord chose.
    fn codec(&self, packet: &rtp::Packet) -> Option<Codec> {
        if Some(packet.ssrc) == self.rtx
            || self
                .layers
                .iter()
                .any(|&(_, rtx, _)| rtx == Some(packet.ssrc))
        {
            return None;
        }
        Codec::from_payload_type(packet.payload_type).or_else(|| {
            (Some(packet.ssrc) == self.video || self.is_layer(packet.ssrc))
                .then_some(self.codec)
                .flatten()
        })
    }
}

/// What a viewer's connection has received, logged while no picture
/// reaches the decoder so a stuck stream shows where it stops.
#[derive(Debug, Default)]
struct Received {
    packets: u64,
    rtcp: u64,
    unopened: u64,
    unparsed: u64,
    /// Packets of a payload type that isn't the streamer's video.
    other: u64,
    video: u64,
    frames: u64,
    unreadable: u64,
    /// Decrypted AV1 frames held while waiting for a usable recovery frame.
    av1_waiting: u64,
    decoded: u64,
    /// Opus frames of the stream's sound, and those that wouldn't decrypt.
    sounds: u64,
    unheard: u64,
    /// Packets on the RTX SSRC: resent video, and padding.
    resent: u64,
    padding: u64,
    /// Video packets that came out of order, those that came after they
    /// were asked for again, those that came too late or twice, and those
    /// never seen.
    reordered: u64,
    recovered: u64,
    late: u64,
    given_up: u64,
    /// Packets asked for again (NACK), and keyframes asked for (PLI).
    asked: u64,
    keyframe_requests: u64,
    /// Frames dropped because the decoder was behind.
    behind: u64,
    payload_types: std::collections::BTreeSet<u8>,
    ssrcs: std::collections::BTreeSet<u32>,
}

/// One SSRC's video on its way to frames.
struct Video {
    reorder: rtp::Reorder,
    assembler: Assembler,
    keyframe_queued: bool,
    /// For receiver reports: the counts at the last one.
    reported: (u32, u32),
}

impl Video {
    fn push_ordered(
        &mut self,
        codec: Codec,
        packet: &rtp::Packet<'_>,
        continue_playback: bool,
    ) -> (rtp::Pushed, bool) {
        let changed = self.assembler.codec() != codec;
        if changed {
            self.assembler = Assembler::new(codec);
            self.keyframe_queued = false;
        }
        // During live playback, drop only the damaged frame and offer subsequent
        // intact frames to the decoder while soft PLI fetches a clean keyframe,
        // avoiding ~0.3 s hard freezes on brief single-packet losses.
        (
            self.assembler
                .push_for_decryption(packet, continue_playback && !changed),
            changed,
        )
    }

    fn require_keyframe(&mut self) {
        self.assembler.wait_for_keyframe();
        self.keyframe_queued = false;
    }
}

fn should_switch_video_ssrc(
    known_alt: bool,
    primary_video: bool,
    has_payload: bool,
    quiet_for: Duration,
) -> bool {
    has_payload
        && ((known_alt && quiet_for >= SIMULCAST_SWITCH_GAP)
            || (primary_video && quiet_for >= UNANNOUNCED_SSRC_SWITCH_GAP))
}

fn is_usable_switch_keyframe(codec: Codec, assembled_keyframe: bool, data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    match codec {
        Codec::Av1 => assembled_keyframe || rtp::av1_recovery_keyframe(data),
        Codec::H264 | Codec::H265 => assembled_keyframe && rtp::starts_at_first_slice(codec, data),
        Codec::Vp8 => assembled_keyframe,
    }
}

struct CandidateLayer {
    prefix: Vec<u8>,
    video: Video,
    codec: Codec,
    started_at: Instant,
    last_packet: Instant,
    last_asked: Instant,
    bytes_buffered: usize,
}

struct PromotedCandidate {
    ssrc: u32,
    codec: Codec,
    video: Video,
    data: Vec<u8>,
    timestamp: u32,
}

/// Bounded staging buffer for higher-quality simulcast upgrade candidates.
/// Keeps the healthy active layer playing until a candidate yields a complete,
/// decrypted, usable keyframe.
#[derive(Default)]
struct CandidatePool {
    entries: HashMap<u32, CandidateLayer>,
}

struct ProbingLayer {
    ssrc: u32,
    codec: Codec,
    video: Video,
    result: oneshot::Receiver<Option<Vec<u8>>>,
    ready: Option<Vec<u8>>,
    timestamp: u32,
    started: std::time::Instant,
    queued: usize,
    obsolete: bool,
}

impl ProbingLayer {
    fn begin(candidate: PromotedCandidate, probe: LayerProbe, now: std::time::Instant) -> Self {
        let PromotedCandidate {
            ssrc,
            codec,
            data,
            timestamp,
            video,
        } = candidate;
        let (tx, result) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let valid = probe(codec, &data);
            let _ = tx.send(valid.then_some(data));
        });
        Self {
            ssrc,
            codec,
            queued: video.reorder.held_payload_bytes(),
            video,
            result,
            ready: None,
            timestamp,
            started: now,
            obsolete: false,
        }
    }

    fn enqueue(&mut self, frames: &FrameSender, shared: &Shared, generation: u64) -> Result<bool> {
        let first_attempt = self.ready.is_none();
        if first_attempt {
            match self.result.try_recv() {
                Ok(Some(data)) => self.ready = Some(data),
                Err(oneshot::error::TryRecvError::Empty) => return Ok(false),
                _ => self.obsolete = true,
            }
        }
        if self.obsolete {
            return Ok(false);
        }
        let Some(data) = self.ready.take() else {
            return Ok(false);
        };
        let frame = ReceivedFrame {
            codec: self.codec,
            data,
            keyframe: true,
            timestamp: self.timestamp,
            keyframe_gen: generation,
            connection: shared.connection.load(Ordering::Acquire),
            ssrc: self.ssrc,
            received_at: self.started,
        };
        shared.queued_frames.fetch_add(1, Ordering::Relaxed);
        match frames.try_send(frame) {
            Ok(()) => Ok(true),
            Err(err) => {
                shared.queued_frames.fetch_sub(1, Ordering::Relaxed);
                match err {
                    channel::TrySendError::Full(f) => {
                        if first_attempt {
                            shared.blocked_promotions.fetch_add(1, Ordering::Relaxed);
                        }
                        self.ready = Some(f.data);
                        Ok(false)
                    }
                    channel::TrySendError::Disconnected(_) => bail!("stream decoder stopped"),
                }
            }
        }
    }
}

impl CandidatePool {
    fn contains(&self, ssrc: u32) -> bool {
        self.entries.contains_key(&ssrc)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn take(&mut self, ssrc: u32) -> Option<Video> {
        self.entries.remove(&ssrc).map(|entry| entry.video)
    }

    fn admit(
        &mut self,
        ssrc: u32,
        codec: Codec,
        held: rtp::Held,
        now: Instant,
        now_std: std::time::Instant,
    ) {
        if !self.entries.contains_key(&ssrc) && self.entries.len() >= MAX_CANDIDATE_LAYERS {
            // Evict the stalest candidate so repeated SSRC changes stay bounded.
            if let Some(evict) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_packet)
                .map(|(&old, _)| old)
            {
                self.entries.remove(&evict);
            }
        }
        let payload_len = held.payload.len();
        if payload_len > MAX_CANDIDATE_BYTES {
            return;
        }
        if self.entries.get(&ssrc).is_some_and(|v| v.codec != codec) {
            self.entries.remove(&ssrc);
        }
        let entry = self.entries.entry(ssrc).or_insert_with(|| CandidateLayer {
            prefix: Vec::new(),
            video: Video {
                reorder: rtp::Reorder::default(),
                assembler: Assembler::new(codec),
                keyframe_queued: false,
                reported: (0, 0),
            },
            codec,
            started_at: now,
            last_packet: now,
            last_asked: now.checked_sub(KEYFRAME_REQUESTS).unwrap_or(now),
            bytes_buffered: 0,
        });
        entry.last_packet = now;
        entry.codec = codec;
        entry.bytes_buffered = entry.bytes_buffered.saturating_add(payload_len);
        if entry.bytes_buffered > MAX_CANDIDATE_BYTES {
            entry.prefix.clear();
            entry.video.reorder.clear();
            entry.video.assembler = Assembler::new(codec);
            entry.video.keyframe_queued = false;
            entry.bytes_buffered = payload_len;
        }
        let resyncs_before = entry.video.reorder.resyncs();
        let _ = entry.video.reorder.insert(held, now_std);
        if entry.video.reorder.resyncs() != resyncs_before {
            entry.video.require_keyframe();
        }
    }

    fn prune(&mut self, streamer: &Streamer, now: Instant) {
        self.entries.retain(|&ssrc, entry| {
            streamer.is_higher_quality_layer(ssrc)
                && now.saturating_duration_since(entry.started_at) < CANDIDATE_TIMEOUT
                && now.saturating_duration_since(entry.last_packet) < VIDEO_PACKET_GAP * 2
        });
    }

    fn next_keyframe_requests(&mut self, now: Instant) -> Vec<u32> {
        let mut ssrcs = Vec::new();
        for (&ssrc, entry) in &mut self.entries {
            if now.saturating_duration_since(entry.last_asked) >= KEYFRAME_REQUESTS {
                entry.last_asked = now;
                ssrcs.push(ssrc);
            }
        }
        ssrcs
    }

    fn collect_nacks(
        &mut self,
        now_std: std::time::Instant,
        rtt: &RttTracker,
    ) -> Vec<(u32, Vec<u16>)> {
        let mut out = Vec::new();
        for (&ssrc, entry) in &mut self.entries {
            let missing = rtt.nacks(
                &mut entry.video.reorder,
                now_std,
                rtt.startup_repair_window(),
            );
            if !missing.is_empty() {
                out.push((ssrc, missing));
            }
        }
        out
    }

    fn drain_promoted(
        &mut self,
        streamer: &Streamer,
        repair_window: Duration,
        now_std: std::time::Instant,
        mut decrypt: impl FnMut(Vec<u8>) -> Option<Vec<u8>>,
    ) -> Option<PromotedCandidate> {
        let mut order: Vec<(u64, u32)> = self
            .entries
            .keys()
            .copied()
            .filter(|&ssrc| streamer.is_higher_quality_layer(ssrc))
            .map(|ssrc| (streamer.layer_quality(ssrc).unwrap_or(0), ssrc))
            .collect();
        order.sort_unstable_by_key(|&(q, _)| std::cmp::Reverse(q));

        let mut promoted: Option<(u32, Codec, Vec<u8>, u32)> = None;
        for (_, ssrc) in order {
            let Some(entry) = self.entries.get_mut(&ssrc) else {
                continue;
            };
            let (ready, _) =
                entry
                    .video
                    .reorder
                    .ready_batch(now_std, repair_window, true, Duration::ZERO);
            for held in ready {
                // Count partial assembly as well as packets in reorder. Do not
                // release the byte budget until the access unit ends.
                if held.marker {
                    entry.bytes_buffered = entry.video.reorder.held_payload_bytes();
                }
                let Some(codec) = streamer.codec(&held.packet()) else {
                    continue;
                };
                entry.codec = codec;
                // Candidates never continue on partial/inter-frames: wait strictly for a clean keyframe.
                // Allow complete standalone configuration access units through
                // assembly, but never enqueue them as a layer switch.
                entry.video.assembler.confirm_keyframe();
                let (pushed, _) = entry.video.push_ordered(codec, &held.packet(), false);
                let Some(frame) = pushed.frame else {
                    continue;
                };
                let Some(mut data) = decrypt(frame.data) else {
                    entry.video.require_keyframe();
                    continue;
                };
                if !frame.keyframe && matches!(codec, Codec::H264 | Codec::H265) {
                    for nal in rtp::nal_units(&data) {
                        let Some(h) = nal.first() else {
                            continue;
                        };
                        if (if codec == Codec::H264 {
                            matches!(h & 31, 7 | 8)
                        } else {
                            matches!((h >> 1) & 63, 32..=34)
                        }) && entry.prefix.len() + nal.len() + 4 <= 65536
                        {
                            entry.prefix.extend_from_slice(&[0, 0, 0, 1]);
                            entry.prefix.extend_from_slice(nal);
                        }
                    }
                }
                if is_usable_switch_keyframe(codec, frame.keyframe, &data) {
                    if !entry.prefix.is_empty() {
                        entry.prefix.append(&mut data);
                        data = std::mem::take(&mut entry.prefix);
                    }
                    entry.video.assembler.confirm_keyframe();
                    entry.video.keyframe_queued = true;
                    promoted = Some((ssrc, codec, data, frame.timestamp));
                    break;
                } else {
                    entry.video.require_keyframe();
                }
            }
            if promoted.is_some() {
                break;
            }
        }

        let (ssrc, codec, data, timestamp) = promoted?;
        let entry = self.entries.remove(&ssrc)?;
        Some(PromotedCandidate {
            ssrc,
            codec,
            video: entry.video,
            data,
            timestamp,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyframeRequestKind {
    /// Soft recovery on ordinary packet/frame loss during live playback: PLI only.
    PliOnly,
    /// Hard recovery (startup, no decoded picture yet, SSRC/layer switch, DAVE transition,
    /// `reset_pipeline`, stall monitor / decoder keyframe request): PLI + FIR.
    PliAndFir,
}

impl KeyframeRequestKind {
    #[cfg(test)]
    fn cooldown(self) -> Duration {
        match self {
            Self::PliOnly => SOFT_PLI_COOLDOWN,
            Self::PliAndFir => KEYFRAME_REQUESTS,
        }
    }

    /// Builds standalone reduced-size RTCP feedback packet(s) (RFC 5506) so
    /// SFUs that reject RR-less multi-packet RTCP still process both PLI and FIR.
    fn build_packets(
        self,
        sender: u32,
        media: u32,
        fir_seq: &AtomicU8,
    ) -> (Vec<u8>, Option<Vec<u8>>) {
        let pli = rtp::picture_loss(sender, media);
        let fir = (self == Self::PliAndFir).then(|| {
            let seq = fir_seq.fetch_add(1, Ordering::Relaxed);
            rtp::full_intra_request(sender, media, seq)
        });
        (pli, fir)
    }
}

async fn send_keyframe_request(
    connection: &mut Connection,
    shared: &Shared,
    media: u32,
    kind: KeyframeRequestKind,
) -> Result<()> {
    let (mut pli, fir) = kind.build_packets(connection.ssrc, media, &shared.fir_seq);
    connection.transport.seal(&mut pli, rtp::RTCP_CLEAR)?;
    send_udp(&connection.udp, &pli).await?;
    if let Some(mut fir) = fir {
        connection.transport.seal(&mut fir, rtp::RTCP_CLEAR)?;
        send_udp(&connection.udp, &fir).await?;
    }
    Ok(())
}

async fn receive_stream(
    server: &StreamServer,
    user: u64,
    channel: u64,
    streamer_id: u64,
    shared: &Shared,
    // Where whole video frames and the sound's Opus frames go.
    (frames, sounds): (FrameSender, channel::SyncSender<ReceivedSound>),
    mut stopped: oneshot::Receiver<()>,
) -> Result<()> {
    let mut failures = 0u32;
    let mut ever_connected = false;
    loop {
        let started = Instant::now();
        match receive_stream_once(
            server,
            user,
            channel,
            streamer_id,
            shared,
            (&frames, &sounds),
            &mut stopped,
        )
        .await
        {
            Ok(false) => return Ok(()),
            Ok(true) => {
                shared.connection.fetch_add(1, Ordering::AcqRel);
                ever_connected = true;
                lock(&shared.offers).retain(|codec| !matches!(codec, Codec::Av1 | Codec::H265));
                shared.keyframe.store(true, Ordering::Relaxed);
                failures = 0;
                continue;
            }
            Err(error) => {
                if matches!(*lock(&shared.link), Link::Connected) {
                    ever_connected = true;
                }
                if !ever_connected || stream_session_ended(&error) {
                    return Err(error);
                }
                if started.elapsed() >= Duration::from_secs(30) {
                    failures = 0;
                }
                failures += 1;
                // Cap quick local retries on the same StreamServer so a stale
                // endpoint/token escalates to a fresh `discord.watch(&key)` instead
                // of looping forever on dead credentials.
                if failures > MAX_LOCAL_RECEIVE_RETRIES
                    || (failures > 1 && started.elapsed() < Duration::from_secs(30))
                {
                    return Err(error);
                }
                shared.connection.fetch_add(1, Ordering::AcqRel);
                tracing::warn!(attempt = failures, error = %error, "watch stream connection dropped; reconnecting");
                *lock(&shared.link) = Link::Connecting;
                shared.keyframe.store(true, Ordering::Relaxed);
                let backoff = Duration::from_millis(500 * u64::from(failures));
                tokio::select! {
                    _ = &mut stopped => return Ok(()),
                    _ = tokio::time::sleep(backoff) => {}
                }
            }
        }
    }
}

/// Returns true when the same watch should reconnect without AV1 and H265.
async fn receive_stream_once(
    server: &StreamServer,
    user: u64,
    channel: u64,
    streamer_id: u64,
    shared: &Shared,
    (frames, sounds): (&FrameSender, &channel::SyncSender<ReceivedSound>),
    stopped: &mut oneshot::Receiver<()>,
) -> Result<bool> {
    let mut connection = tokio::select! {
        _ = &mut *stopped => return Ok(false),
        connection = open(server, user, channel, Role::Receive, shared) => connection?,
    };
    let mut streamer = Streamer {
        user: Some(streamer_id),
        codec: connection.codec,
        ..Streamer::default()
    };
    for (op, data) in std::mem::take(&mut connection.early) {
        streamer.learn(op, &data);
    }
    // Media sink wants: the server forwards video at the quality a client
    // asks for, here everything and the streamer's selected SSRC at full quality.
    send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
    // Punch our UDP 5-tuple immediately so the SFU forwards initial packets even before op 12.
    {
        let mut keepalive = [0u8; 8];
        keepalive[..4].copy_from_slice(&connection.ssrc.to_be_bytes());
        send_udp(&connection.udp, &keepalive).await?;
    }
    *lock(&shared.link) = Link::Connected;

    let mut incoming: HashMap<u32, Video> = HashMap::new();
    let mut candidates = CandidatePool::default();
    let mut asked = Instant::now() - SOFT_PLI_COOLDOWN;
    let mut selected_since = Instant::now();
    let mut last_selected_packet: Option<Instant> = None;
    let mut last_video: Option<Instant> = None;
    let mut last_audio: Option<Instant> = None;
    let mut last_sink_wants = Instant::now();
    let mut last_upgrade_request = Instant::now();
    let mut sink_reasserts = 0u32;
    let mut last_udp_keepalive = Instant::now();
    let mut dave_decrypt_failed_since: Option<Instant> = None;
    let mut dave_reinit_attempted = false;
    let mut rotation = WatchRotation::default();
    let mut consecutive_decrypt_failures = 0u32;
    let mut current_keyframe_gen = shared.keyframe_gen.load(Ordering::Relaxed);
    let mut checking: Option<ProbingLayer> = None;
    let mut last_probe = None;
    let mut last_decoded = shared.decoded.load(Ordering::Relaxed);
    let interval = connection.interval;
    let mut heartbeat = tokio::time::interval_at(Instant::now() + interval, interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut recovering = connection.dave.take_keyframe_needed() || streamer.video.is_some();
    let mut hard_keyframe = recovering;
    let mut fir_nudge = false;
    // Gives up on missing packets and asks for them again even while
    // nothing arrives.
    let mut repairs = tokio::time::interval(REPAIR_TICK);
    repairs.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut reports = tokio::time::interval(Duration::from_secs(1));
    reports.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut twcc = rtp::TwccFeedback::new(std::time::Instant::now());
    let mut twcc_tick = tokio::time::interval(TWCC_INTERVAL);
    twcc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rtt = RttTracker::default();
    // The streamer's last sender report, as its NTP time's middle and when
    // it came, which receiver reports echo for the round trip.
    let mut last_report: Option<(u32, std::time::Instant)> = None;
    let mut datagram = vec![0u8; 4096];
    let mut plain = Vec::with_capacity(2048);
    let mut received = Received::default();
    let mut inbound_media_confirmed = false;
    let mut log = tokio::time::interval_at(Instant::now() + LOG_EVERY, LOG_EVERY);
    log.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Frames handed to the decoder when the log last looked.
    let mut flowing = 0;
    let can_fallback = {
        let offers = lock(&shared.offers);
        offers.contains(&Codec::H264)
            && (offers.contains(&Codec::Av1) || offers.contains(&Codec::H265))
    };
    // First and latest video packet in a stretch without a usable frame.
    let mut stalled_video = None;
    let mut decoded_picture = false;
    loop {
        let ack_deadline = connection.ack_deadline();
        tokio::select! {
            _ = &mut *stopped => {
                let _ = connection.ws.close(None).await;
                return Ok(false);
            }
            _ = tokio::time::sleep_until(ack_deadline.unwrap_or_else(Instant::now)), if ack_deadline.is_some() => {
                connection.check_heartbeat_ack()?;
            }
            _ = heartbeat.tick() => connection.heartbeat().await?,
            message = receive(&mut connection.ws, &mut connection.seq) => {
                let handle_started = Instant::now();
                let message = message?;
                if matches!(&message, Incoming::Dave(serenity_voice_model::Event::DaveMlsProposals(_))) {
                    rotation.begin(&connection.dave, handle_started);
                }
                let handled = connection.handle(message).await?;
                if handle_started.elapsed() >= LOCAL_STALL_TWCC_RESET {
                    twcc.reset_after_local_stall();
                }
                if connection.dave.take_keyframe_needed() {
                    recovering = true;
                    if !decoded_picture {
                        hard_keyframe = true;
                        if let Some(video) = streamer.video.and_then(|ssrc| incoming.get_mut(&ssrc))
                        {
                            video.require_keyframe();
                        }
                        asked = Instant::now() - KEYFRAME_REQUESTS;
                    }
                    tracing::info!(
                        target: "yapfast_stream",
                        decoded_picture,
                        dave = connection.dave.status(),
                        "DAVE transition applied; requesting stream keyframe"
                    );
                }
                if let Some((op, data)) = handled {
                    if op == 6 && let Some(sample) = Connection::acked(&data) {
                        rtt.observe(sample);
                        shared.rtt_ms.store(u64::from(rtt.ms()), Ordering::Relaxed);
                    }
                    if !matches!(op, 2 | 4 | 6) {
                        tracing::debug!(op, "the stream server said");
                    }
                    let previous = streamer.video;
                    let previous_preferred = streamer.preferred_video;
                    streamer.learn(op, &data);
                    if streamer.video != previous {
                        tracing::info!(target: "yapfast_stream", codec = ?streamer.codec,
                            "stream video source changed");
                        incoming.clear();
                        candidates.clear();
                        if let Some(layer)=&mut checking {layer.obsolete=true;}
                        consecutive_decrypt_failures = 0;
                        last_report = None;
                        recovering = true;
                        hard_keyframe = true;
                        fir_nudge = false;
                        asked = Instant::now() - KEYFRAME_REQUESTS;
                        selected_since = Instant::now();
                        last_selected_packet = None;
                        stalled_video = None;
                        sink_reasserts = 0;
                        last_sink_wants = Instant::now();
                        last_upgrade_request = last_sink_wants;
                        send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                    } else if streamer.preferred_video != previous_preferred {
                        candidates.prune(&streamer, Instant::now());
                        last_sink_wants = Instant::now();
                        last_upgrade_request = last_sink_wants;
                        send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                    } else {
                        candidates.prune(&streamer, Instant::now());
                    }
                }
            }
            _ = repairs.tick() => {}
            _ = twcc_tick.tick() => {
                if let Some(media) = streamer.video
                    && let Some(mut feedback) = twcc.build_feedback(
                        connection.ssrc,
                        media,
                        std::time::Instant::now(),
                    )
                {
                    connection.transport.seal(&mut feedback, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &feedback).await?;
                    last_udp_keepalive = Instant::now();
                }
            }
            _ = reports.tick() => {
                let sr_active = last_report
                    .is_some_and(|(_, heard)| heard.elapsed() < Duration::from_secs(5));
                let media_active = last_audio
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                    || sr_active;
                if shared.paused.load(Ordering::Relaxed) {
                    sink_reasserts = 0;
                    last_sink_wants = Instant::now();
                } else if should_reassert_active_media_sink(
                    false,
                    media_active,
                    decoded_picture,
                    hard_keyframe,
                    last_video.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)),
                    last_sink_wants.elapsed(),
                ) {
                    sink_reasserts += 1;
                    if sink_reasserts >= MAX_SINK_REASSERTS {
                        tracing::warn!(
                            target: "yapfast_stream",
                            cycles = sink_reasserts,
                            audio_silent_ms = last_audio.map(|at| at.elapsed().as_millis() as u64),
                            video_silent_ms = last_video.map(|at| at.elapsed().as_millis() as u64),
                            sr_active,
                            video_ssrc = ?streamer.video,
                            codec = ?streamer.codec,
                            "stream video stayed silent despite active media and sink reasserts; reconnecting"
                        );
                        bail!("stream video stopped arriving while stream session remained active");
                    }
                    last_sink_wants = Instant::now();
                    recovering = true;
                    hard_keyframe = true;
                    tracing::info!(
                        target: "yapfast_stream",
                        cycle = sink_reasserts,
                        audio_silent_ms = last_audio.map(|at| at.elapsed().as_millis() as u64),
                        video_silent_ms = last_video.map(|at| at.elapsed().as_millis() as u64),
                        sr_active,
                        video_ssrc = ?streamer.video,
                        codec = ?streamer.codec,
                        "active stream without video packets; reasserting media sink wants"
                    );
                    send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                    if let Some(media) = streamer.video {
                        asked = Instant::now();
                        received.keyframe_requests += 1;
                        send_keyframe_request(
                            &mut connection,
                            shared,
                            media,
                            KeyframeRequestKind::PliAndFir,
                        )
                        .await?;
                    }
                } else if should_reassert_startup_sink(
                    false,
                    decoded_picture,
                    last_video.is_some(),
                    last_sink_wants.elapsed(),
                ) {
                    sink_reasserts += 1;
                    if sink_reasserts >= MAX_STARTUP_SINK_REASSERTS {
                        tracing::warn!(
                            target: "yapfast_stream",
                            cycles = sink_reasserts,
                            video_ssrc = ?streamer.video,
                            codec = ?streamer.codec,
                            "stream video never arrived after connect; escalating to rewatch"
                        );
                        return Err(anyhow::Error::new(StartupVideoTimeout));
                    }
                    last_sink_wants = Instant::now();
                    recovering = true;
                    hard_keyframe = true;
                    tracing::info!(
                        target: "yapfast_stream",
                        cycle = sink_reasserts,
                        video_ssrc = ?streamer.video,
                        codec = ?streamer.codec,
                        "no initial stream video yet; reasserting media sink wants"
                    );
                    send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                    if let Some(media) = streamer.video {
                        asked = Instant::now();
                        received.keyframe_requests += 1;
                        send_keyframe_request(
                            &mut connection,
                            shared,
                            media,
                            KeyframeRequestKind::PliAndFir,
                        )
                        .await?;
                    } else {
                        last_udp_keepalive = Instant::now();
                        let mut packet = [0u8; 8];
                        packet[..4].copy_from_slice(&connection.ssrc.to_be_bytes());
                        send_udp(&connection.udp, &packet).await?;
                    }
                } else if decoded_picture
                    && last_video.is_some_and(|at| at.elapsed() >= Duration::from_secs(10))
                    && last_sink_wants.elapsed() >= Duration::from_secs(10)
                    && let Some(media) = streamer.video
                {
                    // Gentle non-destructive poke for silent screens if the SFU stopped forwarding.
                    last_sink_wants = Instant::now();
                    send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                    asked = Instant::now();
                    received.keyframe_requests += 1;
                    send_keyframe_request(
                        &mut connection,
                        shared,
                        media,
                        KeyframeRequestKind::PliAndFir,
                    )
                    .await?;
                }
                let Some(media) = streamer.video else {
                    if last_udp_keepalive.elapsed() >= VIEWER_UDP_KEEPALIVE {
                        last_udp_keepalive = Instant::now();
                        let mut packet = [0u8; 8];
                        packet[..4].copy_from_slice(&connection.ssrc.to_be_bytes());
                        send_udp(&connection.udp, &packet).await?;
                    }
                    continue;
                };
                let (highest, lost_count, fraction, jitter) = if let Some(video) = incoming.get_mut(&media) {
                    let jitter = video.reorder.jitter();
                    shared.jitter_ms.store(u64::from(jitter / 90), Ordering::Relaxed);
                    if let Some((highest, lost)) = video.reorder.counts() {
                        let (expected, missed) = (
                            highest.wrapping_sub(video.reported.0),
                            lost.saturating_sub(video.reported.1),
                        );
                        let fraction = (u64::from(missed) * 256 / u64::from(expected.max(1))).min(255) as u8;
                        video.reported = (highest, lost);
                        (highest, lost, fraction, jitter)
                    } else {
                        (0, 0, 0, jitter)
                    }
                } else {
                    (0, 0, 0, 0)
                };
                if !shared.paused.load(Ordering::Relaxed)
                    && streamer.is_degraded_layer()
                    && fraction < SIMULCAST_UPGRADE_MAX_LOSS_FRACTION
                    && last_video.is_some_and(|at| at.elapsed() < Duration::from_secs(2))
                    && last_upgrade_request.elapsed() >= SIMULCAST_UPGRADE_POLL
                {
                    last_upgrade_request = Instant::now();
                    last_sink_wants = last_upgrade_request;
                    tracing::debug!(
                        target: "yapfast_stream",
                        current = ?streamer.video,
                        preferred = ?streamer.preferred_video,
                        fraction,
                        "re-requesting preferred simulcast layer"
                    );
                    send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                }
                let (middle, delay) = last_report.map_or((0, 0), |(middle, heard)| {
                    (middle, (heard.elapsed().as_secs_f64() * 65536.0) as u32)
                });
                let mut report = rtp::receiver_report_with_jitter(
                    connection.ssrc,
                    media,
                    (highest, lost_count, fraction),
                    jitter,
                    (middle, delay),
                );
                let remb = rtp::remb_packet(connection.ssrc, &[media], VIEWER_REMB_BPS);
                report.extend_from_slice(&remb);
                if recovering && (hard_keyframe || fir_nudge) {
                    report.extend_from_slice(&rtp::picture_loss(connection.ssrc, media));
                }
                connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                send_udp(&connection.udp, &report).await?;
                last_udp_keepalive = Instant::now();
            }
            _ = log.tick() => {
                tracing::info!(target: "yapfast_stream", packets = received.packets,
                    video = received.video, audio = received.sounds,
                    assembled = received.frames, queued = received.decoded, rejected = received.other,
                    unparsed = received.unparsed, unopened = received.unopened,
                    unreadable = received.unreadable, reordered = received.reordered,
                    resent = received.resent, recovered = received.recovered,
                    asked = received.asked, late = received.late, lost = received.given_up,
                    dropped = received.behind, rtt_ms = rtt.ms(),
                    requests = received.keyframe_requests, codec = ?streamer.codec,
                    payload_types = ?received.payload_types, "stream transport");
                tracing::debug!(?received, "stream received");
                if received.decoded == flowing {
                    let resyncs: u64 = incoming.values().map(|v| v.reorder.resyncs()).sum();
                    tracing::info!(
                        target: "yapfast_stream",
                        ?received,
                        resyncs,
                        video_silent_ms = last_video.map(|at| at.elapsed().as_millis() as u64),
                        audio_silent_ms = last_audio.map(|at| at.elapsed().as_millis() as u64),
                        dave = connection.dave.status(),
                        unreadable = connection.dave.unreadable.as_deref(),
                        streamer_video = ?streamer.video,
                        streamer_codec = ?streamer.codec,
                        "no stream frames reached the decoder lately"
                    );
                } else if flowing == 0 {
                    tracing::info!(frames = received.decoded, "stream frames are reaching the decoder");
                }
                flowing = received.decoded;
            }
            length = recv_udp(&connection.udp, &mut datagram) => {
                let mut next_len = Some(length?);
                let mut drained = 0usize;
                while let Some(len) = next_len {
                    let previous_ssrc = streamer.video;
                    let mut ssrc_switched = false;
                    'packet: {
                        let packet = &datagram[..len];
                        received.packets += 1;
                        if rtp::is_rtcp(packet) {
                            received.rtcp += 1;
                            if connection.transport.open_into(packet, rtp::RTCP_CLEAR, &mut plain) {
                                for (sender, middle) in rtp::sender_reports(&plain) {
                                    if Some(sender) == streamer.video {
                                        last_report = Some((middle, std::time::Instant::now()));
                                    }
                                }
                            }
                            break 'packet;
                        }
                        let Some(clear) = rtp::rtp_clear_len(packet) else {
                            received.unparsed += 1;
                            break 'packet;
                        };
                        if !connection.transport.open_into(packet, clear, &mut plain) {
                            received.unopened += 1;
                            shared.transport_errors.fetch_add(1, Ordering::Relaxed);
                            break 'packet;
                        }
                        let Some(packet) = rtp::parse(&plain) else {
                            received.unparsed += 1;
                            break 'packet;
                        };
                        if !inbound_media_confirmed {
                            inbound_media_confirmed = true;
                            crate::connectivity::note_media_flow(false, true);
                        }
                        let arrived_std = std::time::Instant::now();
                        if let Some(twcc_seq) = rtp::transport_sequence(&plain) {
                            twcc.record(twcc_seq, arrived_std);
                        }
                        received.payload_types.insert(packet.payload_type);
                        if received.ssrcs.len() < 64 {
                            received.ssrcs.insert(packet.ssrc);
                        }
                        if packet.payload_type == rtp::OPUS {
                            received.sounds += 1;
                            shared.audio_packets.fetch_add(1, Ordering::Relaxed);
                            let arrived = Instant::now();
                            if let Some(previous) = last_audio.replace(arrived) {
                                shared.audio_gap_ms.fetch_max((arrived - previous).as_millis() as u64, Ordering::Relaxed);
                            }
                            let sound = ReceivedSound {
                                ssrc: packet.ssrc,
                                sequence: packet.sequence,
                                timestamp: packet.timestamp,
                                data: packet.payload.to_vec(),
                            };
                            if let Some(sound) = rotation.sound(sound, arrived)
                                && !deliver_stream_sound(&mut connection.dave, streamer_id, sound, sounds) {
                                received.unheard += 1;
                            }
                            break 'packet;
                        }
                        let rtx_media = streamer.rtx_media(&packet);
                        let resent = rtx_media.is_some();
                        let mut held = if let Some(media) = rtx_media {
                            received.resent += 1;
                            if let Some((sequence, payload)) = packet.payload.split_first_chunk::<2>()
                                && !payload.is_empty()
                            {
                                let video = incoming.get(&media)
                                    .or_else(|| checking.as_ref().filter(|v| v.ssrc == media).map(|v| &v.video))
                                    .or_else(|| candidates.entries.get(&media).map(|v| &v.video));
                                if !video.is_some_and(|v| v.reorder.missing_packet(u16::from_be_bytes(*sequence))) {
                                    received.late += 1;
                                    shared.late_packets.store(received.late, Ordering::Relaxed);
                                    break 'packet;
                                }
                            }
                            match rtp::Held::unwrap_rtx(&packet, media) {
                                Some(held) => held,
                                None => {
                                    received.padding += 1;
                                    break 'packet;
                                }
                            }
                        } else {
                            rtp::Held::new(&packet)
                        };
                        let Some(codec) = streamer.codec(&held.packet()) else {
                            received.other += 1;
                            break 'packet;
                        };
                        let arrived = Instant::now();
                        if let Some(media) = streamer.video
                            && media != held.ssrc
                        {
                            let quiet_for = last_selected_packet.unwrap_or(selected_since).elapsed();
                            let known_alt = streamer.is_layer(held.ssrc);
                            let has_payload = !held.payload.is_empty();
                            let primary_video = !resent
                                && has_payload
                                && Codec::from_payload_type(held.payload_type).is_some();
                            let upgrade_layer = streamer.is_higher_quality_layer(held.ssrc);
                            if should_switch_video_ssrc(
                                known_alt,
                                primary_video,
                                has_payload,
                                quiet_for,
                            ) {
                                streamer.select_layer(held.ssrc);
                                ssrc_switched = true;
                                // Old layer went quiet: fall back immediately, reusing any staged
                                // candidate reorder/assembler state if already buffered.
                                incoming.clear();
                                if let Some(staged) = candidates.take(held.ssrc) {
                                    incoming.insert(held.ssrc, staged);
                                }
                                candidates.clear();
                        if let Some(layer)=&mut checking {layer.obsolete=true;}
                                consecutive_decrypt_failures = 0;
                                stalled_video = None;
                                selected_since = arrived;
                                last_selected_packet = Some(arrived);
                                last_report = None;
                                recovering = true;
                                hard_keyframe = true;
                                fir_nudge = false;
                                asked = arrived - KEYFRAME_REQUESTS;
                                tracing::info!(
                                    target: "yapfast_stream",
                                    from = media,
                                    to = held.ssrc,
                                    known_alt,
                                    upgrade_layer,
                                    quiet_ms = quiet_for.as_millis() as u64,
                                    codec = ?codec,
                                    "switched stream video SSRC after active layer went quiet"
                                );
                                last_sink_wants = Instant::now();
                                last_upgrade_request = last_sink_wants;
                                send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
                            } else if let Some(layer)=checking.as_mut().filter(|layer|layer.ssrc==held.ssrc){
                                layer.queued=layer.queued.saturating_add(held.payload.len());
                                if layer.queued>MAX_CANDIDATE_BYTES || layer.codec!=codec {layer.obsolete=true;}
                                if !layer.obsolete {
                                    held.payload_type=codec.payload_types().0;
                                    let resyncs=layer.video.reorder.resyncs();
                                    layer.video.reorder.insert(held,arrived_std);
                                    layer.obsolete=layer.video.reorder.resyncs()!=resyncs;
                                }
                                break 'packet;
                            } else if upgrade_layer
                                && ((!resent && !held.payload.is_empty())
                                    || candidates.contains(held.ssrc))
                            {
                                // Keep the current healthy layer playing while collecting the
                                // higher-quality candidate until it yields a complete decrypted keyframe.
                                held.payload_type = codec.payload_types().0;
                                candidates.admit(held.ssrc, codec, held, arrived, arrived_std);
                                break 'packet;
                            } else {
                                received.other += 1;
                                break 'packet;
                            }
                        } else {
                            if streamer.video.is_none() {
                                streamer.select_layer(held.ssrc);
                                selected_since = arrived;
                            }
                            if !resent && !held.payload.is_empty() {
                                last_selected_packet = Some(arrived);
                            }
                        }
                        if !resent && !held.payload.is_empty() {
                            if let Some(previous) = last_video.replace(arrived) {
                                let gap = (arrived - previous).as_millis() as u64;
                                if gap > 0 {
                                    shared.video_gap_ms.fetch_max(gap, Ordering::Relaxed);
                                }
                            }
                            sink_reasserts = 0;
                        }
                        // The watch worker owns stall recovery after its first decoded picture.
                        // Receivers without decoder feedback still need a transport fallback.
                        if can_fallback && !decoded_picture && !resent {
                            match codec {
                                Codec::Av1 | Codec::H265 => {
                                    let started = stalled_video
                                        .filter(|&(_, latest)| arrived - latest < VIDEO_PACKET_GAP)
                                        .map_or(arrived, |(started, _)| started);
                                    stalled_video = Some((started, arrived));
                                }
                                _ => stalled_video = None,
                            }
                        }
                        // Keep the codec inferred at arrival across session updates and reordering.
                        held.payload_type = codec.payload_types().0;
                        received.video += 1;
                        if !resent && !held.payload.is_empty() {
                            shared.video_packets.fetch_add(1, Ordering::Relaxed);
                        }
                        // Packets can name any SSRC: past a few, a new one isn't
                        // given buffers of its own.
                        if incoming.len() >= MAX_SSRCS && !incoming.contains_key(&held.ssrc) {
                            received.other += 1;
                            break 'packet;
                        }
                        let video = incoming.entry(held.ssrc).or_insert_with(|| Video {
                            reorder: rtp::Reorder::default(),
                            assembler: Assembler::new(codec),
                            keyframe_queued: false,
                            reported: (0, 0),
                        });
                        let resyncs_before = video.reorder.resyncs();
                        match video.reorder.insert(held, arrived_std) {
                            rtp::Arrival::New if !resent => {}
                            rtp::Arrival::New | rtp::Arrival::Recovered if resent => {
                                received.recovered += 1;
                                shared.recovered_packets.store(received.recovered, Ordering::Relaxed);
                                if let Some((sample, requests)) = video.reorder.take_recovery_sample() {
                                    rtt.observe_recovery(sample, requests);
                                    shared.rtt_ms.store(u64::from(rtt.ms()), Ordering::Relaxed);
                                }
                            }
                            rtp::Arrival::New | rtp::Arrival::Recovered => {
                                received.reordered += 1;
                                let _ = video.reorder.take_recovery_rtt();
                            }
                            rtp::Arrival::Late => {
                                received.late += 1;
                                shared.late_packets.store(received.late, Ordering::Relaxed);
                            }
                        }
                        if video.reorder.resyncs() != resyncs_before {
                            video.require_keyframe();
                            recovering = true;
                            hard_keyframe = true;
                            asked = arrived - KEYFRAME_REQUESTS;
                        }
                    }
                    drained += 1;
                    if ssrc_switched
                        || streamer.video != previous_ssrc
                        || drained >= MAX_UDP_BURST_PACKETS
                    {
                        break;
                    }
                    next_len = loop {
                        match connection.udp.try_recv(&mut datagram) {
                            Ok(len) => break Some(len),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                break None;
                            }
                            Err(error) if is_transient_udp_error(&error) => {
                                tracing::debug!(%error, "ignoring transient UDP receive error");
                                drained += 1;
                                if drained >= MAX_UDP_BURST_PACKETS {
                                    break None;
                                }
                            }
                            Err(error) => return Err(error.into()),
                        }
                    };
                }
            }
        }
        if shared.reset_pipeline.swap(false, Ordering::Relaxed) {
            tracing::warn!(
                target: "yapfast_stream",
                codec = ?streamer.codec,
                video_ssrc = ?streamer.video,
                video = received.video,
                assembled = received.frames,
                queued = received.decoded,
                av1_waiting = received.av1_waiting,
                unreadable = received.unreadable,
                lost = received.given_up,
                late = received.late,
                unopened = received.unopened,
                other = received.other,
                requests = received.keyframe_requests,
                dave = connection.dave.status(),
                "resetting stream video reorder/assembler pipeline"
            );
            // Reception reports must start over with the reorder window.
            incoming.clear();
            candidates.clear();
            if let Some(layer) = &mut checking {
                layer.obsolete = true;
            }
            consecutive_decrypt_failures = 0;
            recovering = true;
            hard_keyframe = true;
            fir_nudge = false;
            stalled_video = None;
            asked = Instant::now() - KEYFRAME_REQUESTS;
            if let Some(unsub) = streamer.video_unsubscribe_wants() {
                send_json(&mut connection.ws, 15, unsub).await?;
            }
            send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
        }
        if let Some(media) = streamer.video
            && shared.keyframe.swap(false, Ordering::Relaxed)
        {
            shared.soft_keyframe_gen.store(0, Ordering::Relaxed);
            shared.fir_nudge_gen.store(0, Ordering::Relaxed);
            recovering = true;
            hard_keyframe = true;
            fir_nudge = false;
            if let Some(video) = incoming.get_mut(&media) {
                video.require_keyframe();
            }
        } else {
            let soft_req = shared.soft_keyframe_gen.swap(0, Ordering::AcqRel);
            if should_accept_generation_request(soft_req, current_keyframe_gen) {
                recovering = true;
            }
            let fir_req = shared.fir_nudge_gen.swap(0, Ordering::AcqRel);
            if should_accept_generation_request(fir_req, current_keyframe_gen) {
                recovering = true;
                fir_nudge = true;
            }
        }
        let media_now = Instant::now();
        if !rotation.update(&connection.dave, media_now) {
            // Never carry packets across a session teardown or downgrade.
            incoming.clear();
            candidates.clear();
            if let Some(layer) = &mut checking {
                layer.obsolete = true;
            }
            recovering = true;
            hard_keyframe = true;
        }
        while let Some(sound) = rotation.pop_sound(media_now) {
            if !deliver_stream_sound(&mut connection.dave, streamer_id, sound, sounds) {
                received.unheard += 1;
            }
        }
        let now = std::time::Instant::now();
        let live_repair_window = rtt.repair_window();
        let startup_repair_window = rtt.startup_repair_window();
        for (&ssrc, video) in &mut incoming {
            if Some(ssrc) != streamer.video {
                continue;
            }
            let continue_playback = decoded_picture && video.keyframe_queued;
            let repair_window = if continue_playback {
                live_repair_window
            } else {
                startup_repair_window
            };
            let (ready, skipped) =
                video
                    .reorder
                    .ready_batch(now, repair_window, false, rotation.video_hold());
            if skipped > 0 {
                received.given_up += skipped;
                shared
                    .given_up_packets
                    .store(received.given_up, Ordering::Relaxed);
                shared
                    .transport_errors
                    .fetch_add(skipped, Ordering::Relaxed);
                // A batch can also contain intact frames before the gap.
                // Gate at the sequence discontinuity (pushed.lost) below.
                tracing::info!(
                    target: "yapfast_stream",
                    skipped,
                    continue_playback,
                    repair_ms = repair_window.as_millis() as u64,
                    rtt_ms = rtt.ms(),
                    recovered = received.recovered,
                    late = received.late,
                    codec = ?streamer.codec,
                    "stream reorder gave up on missing packets"
                );
            }
            for held in ready {
                let Some(codec) = streamer.codec(&held.packet()) else {
                    continue;
                };
                // Never feed post-loss inter-frames without a clean keyframe: H264/H265
                // missing references, VP8 golden/altref gaps, and AV1 CDF desync all
                // smear the picture until an intact keyframe restores decoder state.
                let continue_now = false;
                let (pushed, changed) = video.push_ordered(codec, &held.packet(), continue_now);
                if changed || pushed.lost {
                    video.require_keyframe();
                    recovering = true;
                    if !hard_keyframe && asked.elapsed() >= Duration::from_millis(120) {
                        asked = Instant::now() - KEYFRAME_REQUESTS;
                    }
                    hard_keyframe = true;
                }
                let Some(frame) = pushed.frame else { continue };
                received.frames += 1;
                let Some(data) = connection.dave.decrypt(streamer_id, frame.data) else {
                    received.unreadable += 1;
                    consecutive_decrypt_failures = consecutive_decrypt_failures.saturating_add(1);
                    shared.transport_errors.fetch_add(1, Ordering::Relaxed);
                    // An isolated decrypt failure on a post-gap frame during live
                    // playback can come from a dropped leading slice (e.g. multi-slice
                    // H265 where byte 2 is encrypted); drop only that frame and request
                    // a soft PLI instead of hard-freezing until the next IDR.
                    if continue_now && pushed.lost && consecutive_decrypt_failures == 1 {
                        recovering = true;
                        continue;
                    }
                    video.require_keyframe();
                    recovering = true;
                    hard_keyframe = true;
                    if connection.dave.protocol_version() != 0 {
                        let failed_since = *dave_decrypt_failed_since.get_or_insert(Instant::now());
                        if !dave_reinit_attempted && failed_since.elapsed() >= DAVE_REINIT_AFTER {
                            dave_reinit_attempted = true;
                            let out = connection.dave.force_reinit();
                            if !out.is_empty() {
                                send_out(&mut connection.ws, out).await?;
                            }
                            asked = Instant::now() - KEYFRAME_REQUESTS;
                        } else if dave_reinit_attempted
                            && failed_since.elapsed() >= DAVE_RECONNECT_AFTER
                        {
                            bail!("DAVE decryption failed continuously for stream video");
                        }
                    }
                    continue;
                };
                consecutive_decrypt_failures = 0;
                dave_decrypt_failed_since = None;
                dave_reinit_attempted = false;
                if (pushed.lost || frame.keyframe)
                    && matches!(codec, Codec::H264 | Codec::H265)
                    && !rtp::starts_at_first_slice(codec, &data)
                {
                    video.require_keyframe();
                    recovering = true;
                    hard_keyframe = true;
                    continue;
                }
                // AV1 can refresh without the RTP N bit. A replay PLI or FIR asks
                // for a new keyframe but does not invalidate decoder references.
                let keyframe =
                    frame.keyframe || (codec == Codec::Av1 && rtp::av1_recovery_keyframe(&data));
                if codec == Codec::Av1 && !keyframe && (hard_keyframe || !video.keyframe_queued) {
                    received.av1_waiting += 1;
                    continue;
                }
                let frame_gen = if keyframe {
                    current_keyframe_gen.saturating_add(1)
                } else {
                    current_keyframe_gen
                };
                let frame = ReceivedFrame {
                    connection: shared.connection.load(Ordering::Acquire),
                    ssrc,
                    codec,
                    data,
                    keyframe,
                    timestamp: frame.timestamp,
                    keyframe_gen: frame_gen,
                    received_at: std::time::Instant::now(),
                };
                shared.queued_frames.fetch_add(1, Ordering::Relaxed);
                match frames.try_send(frame) {
                    Ok(()) => {
                        received.decoded += 1;
                        video.keyframe_queued |= keyframe;
                        if keyframe {
                            video.assembler.confirm_keyframe();
                            current_keyframe_gen = frame_gen;
                            shared
                                .keyframe_gen
                                .store(current_keyframe_gen, Ordering::Release);
                            recovering = false;
                            hard_keyframe = false;
                            fir_nudge = false;
                        }
                        if !shared.watch_decoded.load(Ordering::Relaxed) {
                            stalled_video = None;
                        }
                    }
                    Err(channel::TrySendError::Full(_)) => {
                        shared.queued_frames.fetch_sub(1, Ordering::Relaxed);
                        received.behind += 1;
                        shared.transport_errors.fetch_add(1, Ordering::Relaxed);
                        tracing::info!(
                            target: "yapfast_stream",
                            behind = received.behind,
                            codec = ?codec,
                            "stream receive queue full; requesting recovery keyframe"
                        );
                        video.require_keyframe();
                        recovering = true;
                        hard_keyframe = true;
                        fir_nudge = false;
                    }
                    Err(channel::TrySendError::Disconnected(_)) => return Ok(false),
                }
            }
            let missing = rtt.nacks(&mut video.reorder, now, repair_window);
            if !missing.is_empty() {
                received.asked += missing.len() as u64;
                shared.nack_asked.store(received.asked, Ordering::Relaxed);
                let mut request = rtp::nack(connection.ssrc, ssrc, &missing);
                connection.transport.seal(&mut request, rtp::RTCP_CLEAR)?;
                send_udp(&connection.udp, &request).await?;
            }
        }
        let now_async = Instant::now();
        candidates.prune(&streamer, now_async);
        if checking.is_none()
            && last_probe.is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_REQUESTS)
            && let Some(candidate) =
                candidates.drain_promoted(&streamer, startup_repair_window, now, |data| {
                    connection.dave.decrypt(streamer_id, data)
                })
        {
            last_probe = Some(now);
            checking = Some(ProbingLayer::begin(
                candidate,
                *shared.probe.get().expect("receiver probe"),
                now,
            ));
        }
        let frame_gen = current_keyframe_gen.saturating_add(1);
        let mut accepted = false;
        if let Some(probe) = checking.as_mut() {
            probe.obsolete |= !streamer.is_higher_quality_layer(probe.ssrc)
                || now.saturating_duration_since(probe.started) > VIDEO_PACKET_GAP;
            accepted = probe.enqueue(frames, shared, frame_gen)?;
            // Keep a cancelled probe until its single bounded blocking job has exited.
            if probe.obsolete
                && (probe.ready.is_some()
                    || probe.result.try_recv() != Err(oneshot::error::TryRecvError::Empty))
            {
                checking = None;
            }
        }
        if accepted && let Some(promoted) = checking.take() {
            candidates.clear();
            let from = streamer.video;
            let to = promoted.ssrc;
            let codec = promoted.codec;
            streamer.select_layer(to);
            incoming.clear();
            incoming.insert(to, promoted.video);
            consecutive_decrypt_failures = 0;
            dave_decrypt_failed_since = None;
            dave_reinit_attempted = false;
            stalled_video = None;
            selected_since = now_async;
            last_selected_packet = Some(now_async);
            last_video = Some(now_async);
            last_report = None;
            sink_reasserts = 0;
            received.frames += 1;
            received.decoded += 1;
            current_keyframe_gen = frame_gen;
            shared.keyframe_gen.store(frame_gen, Ordering::Release);
            recovering = false;
            hard_keyframe = false;
            fir_nudge = false;
            tracing::info!(
                target: "yapfast_stream",
                ?from,
                to,
                ?codec,
                "promoted staged simulcast upgrade layer on verified keyframe"
            );
            last_sink_wants = now_async;
            last_upgrade_request = now_async;
            send_json(&mut connection.ws, 15, streamer.media_sink_wants()).await?;
        } else {
            for (cand_ssrc, missing) in candidates.collect_nacks(now, &rtt) {
                received.asked += missing.len() as u64;
                shared.nack_asked.store(received.asked, Ordering::Relaxed);
                let mut request = rtp::nack(connection.ssrc, cand_ssrc, &missing);
                connection.transport.seal(&mut request, rtp::RTCP_CLEAR)?;
                send_udp(&connection.udp, &request).await?;
            }
            for cand_ssrc in candidates.next_keyframe_requests(now_async) {
                received.keyframe_requests += 1;
                send_keyframe_request(
                    &mut connection,
                    shared,
                    cand_ssrc,
                    KeyframeRequestKind::PliAndFir,
                )
                .await?;
            }
        }
        let decoded_now = shared.decoded.load(Ordering::Relaxed);
        if decoded_now != last_decoded {
            last_decoded = decoded_now;
            decoded_picture = shared.watch_decoded.load(Ordering::Relaxed);
            stalled_video = None;
        }
        if can_fallback && shared.unsupported_codec.swap(false, Ordering::Relaxed) {
            tracing::warn!(
                target: "yapfast_stream",
                codec = ?streamer.codec,
                "stream frame uses an unsupported pixel format; retrying the stream with H264"
            );
            let _ = connection.ws.close(None).await;
            return Ok(true);
        }
        // Ask for a keyframe after a loss (soft PLI), on non-gating FIR nudge
        // (when an encoder ignores PliOnly during sustained recovery), or during
        // hard recovery (PLI + FIR at the fast cadence).
        let (request_kind, cooldown) = if hard_keyframe || !decoded_picture {
            (KeyframeRequestKind::PliAndFir, KEYFRAME_REQUESTS)
        } else if fir_nudge {
            (KeyframeRequestKind::PliAndFir, rtt.soft_pli_cooldown())
        } else {
            (KeyframeRequestKind::PliOnly, rtt.soft_pli_cooldown())
        };
        if recovering
            && asked.elapsed() >= cooldown
            && let Some(media) = streamer.video
        {
            asked = Instant::now();
            fir_nudge = false;
            received.keyframe_requests += 1;
            tracing::info!(
                target: "yapfast_stream",
                kind = ?request_kind,
                cooldown_ms = cooldown.as_millis() as u64,
                waiting = incoming.get(&media).is_some_and(|v| v.assembler.is_waiting()),
                lost = received.given_up,
                requests = received.keyframe_requests,
                codec = ?streamer.codec,
                "sent stream keyframe request"
            );
            send_keyframe_request(&mut connection, shared, media, request_kind).await?;
            // Replay and the decoder schedule their own soft retries. Only
            // startup and hard recovery need repeated requests from transport.
            recovering = hard_keyframe || !decoded_picture;
        }
        if stalled_video.is_some_and(|(started, latest)| {
            started.elapsed() >= VIDEO_RECOVERY_GRACE && latest.elapsed() < VIDEO_PACKET_GAP
        }) {
            tracing::warn!(target: "yapfast_stream", codec = ?streamer.codec,
                queued = received.decoded, unreadable = received.unreadable,
                "video packets arrived without a usable frame; retrying the stream with H264");
            let _ = connection.ws.close(None).await;
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn frame_rate_updates_advertising_and_pacing_without_a_resize() {
        let sender = StreamSender {
            frames: mpsc::channel(1).0,
            sounds: mpsc::channel(1).0,
            shared: Shared::new((1280, 720)),
        };
        for (input, expected) in [(0, 1), (7, 7), (10, 10), (60, 60), (192, 60), (13, 13)] {
            sender.set_frame_rate(input);
            let fps = sender.shared.frame_rate.load(Ordering::Relaxed) as u32;
            let params = video_attributes(1, 2, 3, *lock(&sender.shared.size), fps);
            assert_eq!(params["streams"][0]["max_framerate"], expected);
            assert_eq!(params["streams"][0]["max_resolution"]["width"], 1280);
            assert_eq!(
                pacing_rate(600000, 120000, fps),
                pacing_rate(600000, 120000, expected)
            );
        }
    }

    use super::*;

    #[test]
    fn membership_change_limits_audio_delay_and_drops_queued_media_on_teardown() {
        let now = Instant::now();
        let mut watch = WatchRotation::default();
        let sound = |sequence| ReceivedSound {
            ssrc: 7,
            sequence,
            timestamp: 960 * u32::from(sequence),
            data: vec![1],
        };
        assert_eq!(watch.sound(sound(1), now).unwrap().sequence, 1);
        watch.pending = Some((1, now + WatchRotation::LIMIT));
        assert!(watch.sound(sound(2), now).is_none());
        assert!(watch.pop_sound(now + Duration::from_millis(19)).is_none());
        assert_eq!(
            watch
                .pop_sound(now + Duration::from_millis(20))
                .unwrap()
                .sequence,
            2
        );
        for sequence in 3..9 {
            assert!(watch.sound(sound(sequence), now).is_none());
        }
        assert_eq!(watch.sound(sound(9), now).unwrap().sequence, 3);
        assert!(!watch.update(&Dave::new(1, 2), now));
        assert!(watch.pop_sound(now + WatchRotation::LIMIT).is_none());
        assert!(watch.video_hold().is_zero());
    }

    #[test]
    fn expired_stream_session_does_not_retry() {
        let expired = anyhow::Error::new(Closed {
            code: Some(4006),
            reason: String::new(),
        });
        let timed_out = anyhow::Error::new(Closed {
            code: Some(4009),
            reason: String::new(),
        });
        let dropped = anyhow::Error::new(Closed {
            code: None,
            reason: String::new(),
        });
        let crashed = anyhow::Error::new(Closed {
            code: Some(4015),
            reason: String::new(),
        });
        assert!(stream_session_ended(&expired));
        assert!(stream_session_ended(&timed_out));
        assert!(!stream_session_ended(&dropped));
        assert!(!stream_session_ended(&crashed));
        assert!(!stream_session_ended(&anyhow::anyhow!("connection reset")));
    }

    #[test]
    fn paces_frames_by_the_target() {
        // A 40 kB frame at 4 Mbit/s goes out at 10 Mbit/s, in 32 ms.
        assert_eq!(pacing_rate(4_000_000, 40_000, 30), 10_000_000);
        // A 200 kB keyframe goes out within two frames, 67 ms at 30 fps,
        // not 160 ms at 2.5 times the target.
        assert_eq!(pacing_rate(4_000_000, 200_000, 30), 24_000_000);
        assert_eq!(pacing_rate(4_000_000, 200_000, 60), 48_000_000);
    }

    #[test]
    fn schedules_a_frame_past_its_burst() {
        let started = Instant::now();
        // Ten packets of 1000 bytes at 8 Mbit/s: a millisecond each past
        // the first eight, which go at once.
        let due: Vec<_> = schedule(started, vec![vec![0; 1000]; 10], 8_000_000)
            .map(|(due, _)| due - started)
            .collect();
        assert_eq!(due[..BURST], [Duration::ZERO; BURST]);
        assert_eq!(
            due[BURST..],
            [Duration::from_millis(8), Duration::from_millis(9)]
        );
    }

    #[test]
    fn learns_the_streamers_video() {
        let mut streamer = Streamer::default();
        streamer.learn(
            12,
            &json!({"user_id": "2", "audio_ssrc": 10, "video_ssrc": 11, "rtx_ssrc": 12}),
        );
        streamer.learn(14, &json!({"video_codec": "H264"}));
        let packet = |ssrc: u32, payload_type: u8| rtp::Packet {
            payload_type,
            marker: false,
            sequence: 0,
            timestamp: 0,
            ssrc,
            payload: &[],
        };
        assert_eq!(
            streamer.codec(&packet(11, rtp::VP8)),
            Some(Codec::Vp8),
            "by payload type"
        );
        assert_eq!(
            streamer.codec(&packet(11, 96)),
            Some(Codec::H264),
            "by Discord's choice"
        );
        assert_eq!(
            streamer.codec(&packet(12, rtp::VP8)),
            None,
            "retransmissions aren't frames"
        );
        assert_eq!(streamer.codec(&packet(30, 96)), None);
        streamer.learn(12, &json!({"video_ssrc": 13}));
        assert!(streamer.retransmission(&packet(14, Codec::H264.payload_types().1)));
        assert!(!streamer.retransmission(&packet(13, Codec::H264.payload_types().0)));
        assert_eq!(
            streamer.rtx, None,
            "the old video RTX belongs to the old source"
        );
    }

    #[test]
    fn an_inactive_layer_cannot_replace_the_active_video_and_rtx() {
        let mut streamer = Streamer::default();
        streamer.learn(12, &json!({"video_ssrc": 11, "rtx_ssrc": 12}));
        streamer.learn(
            12,
            &json!({
                "video_ssrc": 11, "rtx_ssrc": 12,
                "streams": [
                    {"type":"video","ssrc":11,"rtx_ssrc":12,"active":true,"quality":100},
                    {"type":"video","ssrc":13,"rtx_ssrc":14,"active":false,"quality":100}
                ]
            }),
        );
        assert_eq!((streamer.video, streamer.rtx), (Some(11), Some(12)));
        streamer.learn(
            12,
            &json!({
                "video_ssrc": 11, "rtx_ssrc": 12,
                "streams": [
                    {"type":"video","ssrc":11,"rtx_ssrc":12,"active":false},
                    {"type":"video","ssrc":13,"rtx_ssrc":14,"active":true}
                ]
            }),
        );
        assert_eq!((streamer.video, streamer.rtx), (Some(13), Some(14)));
    }

    #[test]
    fn codec_changes_follow_rtp_order_and_keep_delivering_frames() {
        let streamer = Streamer {
            video: Some(11),
            ..Streamer::default()
        };
        let mut video = Video {
            reorder: rtp::Reorder::default(),
            assembler: Assembler::new(Codec::H264),
            keyframe_queued: false,
            reported: (0, 0),
        };
        let now = std::time::Instant::now();
        let packet = |sequence, codec: Codec, payload: &[u8]| rtp::Held {
            payload_type: codec.payload_types().0,
            marker: true,
            sequence,
            timestamp: u32::from(sequence) * 3000,
            ssrc: 11,
            payload: payload.to_vec(),
        };
        let drain = |video: &mut Video| {
            video
                .reorder
                .ready(now)
                .0
                .into_iter()
                .map(|held| {
                    let packet = held.packet();
                    let codec = streamer.codec(&packet).unwrap();
                    let (pushed, _) = video.push_ordered(codec, &packet, false);
                    (codec, pushed.frame.expect("ordered frame").keyframe)
                })
                .collect::<Vec<_>>()
        };
        video
            .reorder
            .insert(packet(1, Codec::H264, &[0x65, 1]), now);
        assert_eq!(drain(&mut video), [(Codec::H264, true)]);
        video
            .reorder
            .insert(packet(3, Codec::Vp8, &[0x10, 0x10]), now);
        assert!(drain(&mut video).is_empty());
        let retransmitted = rtp::Packet {
            payload_type: Codec::H264.payload_types().1,
            marker: true,
            sequence: 50,
            timestamp: 6000,
            ssrc: 12,
            payload: &[0, 2, 0x61, 1],
        };
        assert!(streamer.retransmission(&retransmitted));
        let repaired = rtp::Held::unwrap_rtx(&retransmitted, 11).unwrap();
        assert_eq!(video.reorder.insert(repaired, now), rtp::Arrival::Recovered);
        assert_eq!(
            drain(&mut video),
            [(Codec::H264, false), (Codec::Vp8, true)]
        );
        for sequence in 4..100 {
            video
                .reorder
                .insert(packet(sequence, Codec::Vp8, &[0x10, 0x11]), now);
            assert_eq!(drain(&mut video), [(Codec::Vp8, false)]);
        }
    }

    #[test]
    fn tracks_simulcast_layers_and_filters_other_users_video() {
        let mut streamer = Streamer {
            user: Some(42),
            codec: Some(Codec::H265),
            ..Streamer::default()
        };
        streamer.learn(
            12,
            &json!({
                "user_id": "99",
                "video_ssrc": 9001,
                "rtx_ssrc": 9002
            }),
        );
        assert_eq!(streamer.video, None, "ignores op 12 for another user");

        streamer.learn(
            12,
            &json!({
                "user_id": "42",
                "audio_ssrc": 5000,
                "video_ssrc": 5001,
                "rtx_ssrc": 5002,
                "streams": [
                    {"type":"video","rid":"100","ssrc":5001,"rtx_ssrc":5002,"active":true,"quality":100},
                    {"type":"video","rid":"50","ssrc":5011,"rtx_ssrc":5012,"active":true,"quality":50}
                ]
            }),
        );
        assert_eq!((streamer.video, streamer.rtx), (Some(5001), Some(5002)));
        assert_eq!(streamer.preferred_video, Some(5001));
        assert_eq!(
            streamer.media_sink_wants(),
            json!({
                "any": 100,
                "5001": 100,
                "pixelCounts": {"5001": STREAM_MAX_PIXEL_COUNT}
            })
        );
        assert!(streamer.is_layer(5001));
        assert!(streamer.is_layer(5011));
        assert!(!streamer.is_degraded_layer());

        let alt_rtx = rtp::Packet {
            payload_type: Codec::H265.payload_types().1,
            marker: true,
            sequence: 7,
            timestamp: 3000,
            ssrc: 5012,
            payload: &[0, 4, 0x42, 0x01],
        };
        assert_eq!(streamer.rtx_media(&alt_rtx), Some(5011));

        // Dropping temporarily to quality 50 keeps `preferred_video` at quality 100
        // and continues asking Discord for 5001 + pixelCounts in op 15.
        streamer.select_layer(5011);
        assert_eq!((streamer.video, streamer.rtx), (Some(5011), Some(5012)));
        assert_eq!(streamer.preferred_video, Some(5001));
        assert!(streamer.is_degraded_layer());
        assert!(streamer.is_higher_quality_layer(5001));
        assert!(!streamer.is_higher_quality_layer(5011));
        assert_eq!(
            streamer.media_sink_wants(),
            json!({
                "any": 100,
                "5001": 100,
                "pixelCounts": {"5001": STREAM_MAX_PIXEL_COUNT}
            })
        );

        // Repeated op 12 while 5011 is still active does NOT disrupt `video` blindly;
        // upgrading happens once primary packets arrive on 5001.
        streamer.learn(
            12,
            &json!({
                "user_id": "42",
                "video_ssrc": 5001,
                "rtx_ssrc": 5002,
                "streams": [
                    {
                        "type":"video","rid":"100","ssrc":5001,"rtx_ssrc":5002,
                        "active":true,"quality":100,
                        "max_resolution":{"width":1920,"height":1080}
                    },
                    {"type":"video","rid":"50","ssrc":5011,"rtx_ssrc":5012,"active":true,"quality":50}
                ]
            }),
        );
        assert_eq!(streamer.video, Some(5011));
        assert_eq!(streamer.preferred_video, Some(5001));
        assert_eq!(
            streamer.media_sink_wants(),
            json!({
                "any": 100,
                "5001": 100,
                "pixelCounts": {"5001": STREAM_MIN_PIXEL_COUNT}
            })
        );

        // Primary packet from 5001 triggers immediate upward switch.
        streamer.select_layer(5001);
        assert_eq!((streamer.video, streamer.rtx), (Some(5001), Some(5002)));
        assert!(!streamer.is_degraded_layer());
        assert!(!streamer.is_higher_quality_layer(5001));
    }

    #[test]
    fn keyframe_request_kind_separates_soft_pli_and_hard_pli_fir() {
        let fir_seq = AtomicU8::new(3);
        assert_eq!(KeyframeRequestKind::PliOnly.cooldown(), SOFT_PLI_COOLDOWN);
        assert_eq!(KeyframeRequestKind::PliAndFir.cooldown(), KEYFRAME_REQUESTS);

        let (soft_pli, soft_fir) = KeyframeRequestKind::PliOnly.build_packets(11, 22, &fir_seq);
        assert_eq!(
            rtp::rtcp_kinds(&soft_pli),
            vec![("206/1".into(), String::new())]
        );
        assert!(soft_fir.is_none());
        assert_eq!(
            fir_seq.load(Ordering::Relaxed),
            3,
            "soft PLI must not send FIR or advance fir_seq"
        );

        let (hard_pli, hard_fir) = KeyframeRequestKind::PliAndFir.build_packets(11, 22, &fir_seq);
        assert_eq!(
            rtp::rtcp_kinds(&hard_pli),
            vec![("206/1".into(), String::new())],
            "PLI must be sent as its own standalone RTCP packet"
        );
        assert_eq!(
            rtp::rtcp_kinds(&hard_fir.expect("hard recovery emits FIR")),
            vec![("206/4".into(), String::new())],
            "FIR must be sent as its own standalone RTCP packet"
        );
        assert_eq!(fir_seq.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn video_unsubscribe_wants_zeroes_video_ssrcs_and_preserves_audio() {
        let mut streamer = Streamer::default();
        assert!(streamer.video_unsubscribe_wants().is_none());
        streamer.learn(
            12,
            &json!({
                "video_ssrc": 5001,
                "rtx_ssrc": 5002,
                "streams": [
                    {"type": "video", "ssrc": 5001, "rtx_ssrc": 5002, "active": true, "quality": 100},
                    {"type": "video", "ssrc": 5011, "rtx_ssrc": 5012, "active": true, "quality": 50}
                ]
            }),
        );
        assert_eq!(
            streamer.video_unsubscribe_wants(),
            Some(json!({"any": 100, "5001": 0, "5011": 0}))
        );
    }

    #[test]
    fn video_continues_live_playback_after_loss_and_gates_on_require_keyframe() {
        let mut video = Video {
            reorder: rtp::Reorder::default(),
            assembler: Assembler::new(Codec::H265),
            keyframe_queued: false,
            reported: (0, 0),
        };
        fn pkt(sequence: u16, timestamp: u32, marker: bool, payload: &[u8]) -> rtp::Packet<'_> {
            rtp::Packet {
                payload_type: Codec::H265.payload_types().0,
                marker,
                sequence,
                timestamp,
                ssrc: 11,
                payload,
            }
        }
        let idr = [19u8 << 1, 1, 0x80, 0xaa];
        let p_first_slice = [1u8 << 1, 1, 0x80, 0xbb];
        let p_cont_fu = [49u8 << 1, 1, 0x40 | 1, 0x00, 0xcc];

        // Initial clean IDR establishes playback.
        let (first, _) = video.push_ordered(Codec::H265, &pkt(1, 90, true, &idr), false);
        assert!(first.frame.is_some_and(|f| f.keyframe));
        video.keyframe_queued = true;

        // During live playback, a damaged mid-frame packet (gap + FU continuation without S=1)
        // is dropped with `lost = true` (triggering soft PLI), yet does NOT gate subsequent
        // intact frames behind `waiting = true`.
        let (damaged, _) = video.push_ordered(Codec::H265, &pkt(3, 180, true, &p_cont_fu), true);
        assert!(damaged.frame.is_none() && damaged.lost);
        assert!(!video.assembler.is_waiting());

        // Very next intact P-frame flows immediately without ~0.3 s IDR freeze.
        let (next_p, _) = video.push_ordered(Codec::H265, &pkt(4, 270, true, &p_first_slice), true);
        assert!(next_p.frame.is_some_and(|f| !f.keyframe));
        assert!(!video.assembler.is_waiting());

        // A single lost packet between two complete frames (e.g. lost padding probe or dropped
        // single-packet non-ref frame) lets the next intact first-slice P-frame pass directly
        // while still signaling `lost = true` for soft PLI.
        let (clean_after_gap, _) =
            video.push_ordered(Codec::H265, &pkt(6, 360, true, &p_first_slice), true);
        assert!(clean_after_gap.lost);
        assert!(clean_after_gap.frame.is_some_and(|f| !f.keyframe));

        // Explicit require_keyframe (e.g. DAVE decrypt failure, SSRC switch, or decoder reset)
        // gates P-frames until a fresh IDR arrives.
        video.require_keyframe();
        assert!(!video.keyframe_queued);
        let (gated_p, _) =
            video.push_ordered(Codec::H265, &pkt(7, 450, true, &p_first_slice), false);
        assert!(gated_p.frame.is_none() && gated_p.lost);
        assert!(video.assembler.is_waiting());
        let (idr2, _) = video.push_ordered(Codec::H265, &pkt(8, 540, true, &idr), false);
        assert!(idr2.frame.is_some_and(|f| f.keyframe));
        assert!(!video.assembler.is_waiting());
    }

    #[test]
    fn av1_gates_on_keyframe_after_packet_loss_and_clears_waiting_only_on_recovery_keyframe() {
        let mut video = Video {
            reorder: rtp::Reorder::default(),
            assembler: Assembler::new(Codec::Av1),
            keyframe_queued: false,
            reported: (0, 0),
        };
        let mut packetizer = Packetizer::new(11, Codec::Av1);
        let key_obu = [
            // OBU_SEQUENCE_HEADER (type 1, has_size)
            (1 << 3) | 2,
            2,
            0x00,
            0x00,
            // OBU_FRAME (type 6, has_size): show_existing=0, frame_type=KEY_FRAME(0)
            (6 << 3) | 2,
            2,
            0x00,
            0x11,
        ];
        let inter_obu = [
            // OBU_FRAME (type 6, has_size): show_existing=0, frame_type=INTER_FRAME(1)
            (6 << 3) | 2,
            2,
            0x20,
            0x22,
        ];

        // 1. Initial AV1 keyframe establishes playback.
        let p0 = packetizer.packets(&key_obu, 90, true);
        assert_eq!(p0.len(), 1);
        let raw0 = rtp::parse(&p0[0]).unwrap();
        let (first, _) = video.push_ordered(Codec::Av1, &raw0, false);
        let first_frame = first.frame.expect("initial AV1 keyframe");
        assert!(first_frame.keyframe);
        video.assembler.confirm_keyframe();
        video.keyframe_queued = true;
        assert!(!video.assembler.is_waiting());

        // 2. Skip one RTP sequence number (lost AV1 frame) and deliver the next inter-frame.
        let _dropped = packetizer.packets(&inter_obu, 180, false);
        let p2 = packetizer.packets(&inter_obu, 270, false);
        let raw2 = rtp::parse(&p2[0]).unwrap();
        let (after_loss, _) = video.push_ordered(Codec::Av1, &raw2, false);
        assert!(after_loss.lost);
        assert!(
            video.assembler.is_waiting(),
            "AV1 assembler must stay waiting until recovery keyframe is verified post-decrypt"
        );
        video.require_keyframe();
        assert!(!video.keyframe_queued);

        // 3. Another non-keyframe inter-frame still does not clear `waiting`.
        let p3 = packetizer.packets(&inter_obu, 360, false);
        let raw3 = rtp::parse(&p3[0]).unwrap();
        let (still_inter, _) = video.push_ordered(Codec::Av1, &raw3, false);
        if let Some(candidate) = still_inter.frame {
            assert!(!candidate.keyframe);
            assert!(!rtp::av1_recovery_keyframe(&candidate.data));
        }
        assert!(video.assembler.is_waiting());

        // 4. Recovery keyframe verifies and clears `waiting`.
        let p4 = packetizer.packets(&key_obu, 450, true);
        let raw4 = rtp::parse(&p4[0]).unwrap();
        let (recovered, _) = video.push_ordered(Codec::Av1, &raw4, false);
        let recovered_frame = recovered.frame.expect("recovery AV1 keyframe");
        assert!(recovered_frame.keyframe || rtp::av1_recovery_keyframe(&recovered_frame.data));
        video.assembler.confirm_keyframe();
        video.keyframe_queued = true;
        assert!(!video.assembler.is_waiting());
    }

    #[test]
    fn unannounced_ssrc_switch_and_keyframe_cooldowns_avoid_1s_freezes() {
        assert!(UNANNOUNCED_SSRC_SWITCH_GAP < Duration::from_millis(500));
        assert!(SIMULCAST_SWITCH_GAP < Duration::from_millis(500));
        assert!(KEYFRAME_REQUESTS < Duration::from_millis(500));
        assert!(SOFT_PLI_COOLDOWN < Duration::from_millis(500));

        assert!(!should_switch_video_ssrc(
            false,
            true,
            true,
            Duration::from_millis(100)
        ));
        assert!(should_switch_video_ssrc(
            false,
            true,
            true,
            UNANNOUNCED_SSRC_SWITCH_GAP
        ));
        assert!(should_switch_video_ssrc(
            true,
            false,
            true,
            SIMULCAST_SWITCH_GAP
        ));
        // Upgrading to a higher layer must NOT switch immediately while the active layer is alive.
        assert!(!should_switch_video_ssrc(true, true, true, Duration::ZERO));
        // Empty RTP padding packets on an alternate SSRC must NEVER switch away from a healthy layer.
        assert!(!should_switch_video_ssrc(
            true,
            true,
            false,
            Duration::from_secs(5)
        ));
        assert!(!should_switch_video_ssrc(
            false,
            true,
            false,
            Duration::from_secs(5)
        ));
    }

    #[test]
    fn simulcast_candidate_switching_preserves_healthy_layer_and_switches_only_on_usable_keyframe()
    {
        let mut streamer = Streamer::default();
        streamer.learn(
            12,
            &json!({
                "video_ssrc": 100,
                "rtx_ssrc": 101,
                "streams": [
                    {"type":"video","ssrc":100,"rtx_ssrc":101,"active":true,"quality":50},
                    {"type":"video","ssrc":200,"rtx_ssrc":201,"active":true,"quality":100}
                ]
            }),
        );
        // Currently watching 720p (ssrc 100, quality 50) while 1080p (ssrc 200, quality 100) is preferred.
        streamer.select_layer(100);
        assert!(streamer.is_higher_quality_layer(200));
        assert!(!streamer.is_higher_quality_layer(100));

        let mut active_720 = Video {
            reorder: rtp::Reorder::default(),
            assembler: Assembler::new(Codec::H264),
            keyframe_queued: false,
            reported: (0, 0),
        };
        let mut candidates = CandidatePool::default();
        let t0 = Instant::now();
        let t0_std = std::time::Instant::now();

        let h264_pkt = |ssrc: u32, seq: u16, ts: u32, payload: &[u8]| rtp::Held {
            payload_type: Codec::H264.payload_types().0,
            marker: true,
            sequence: seq,
            timestamp: ts,
            ssrc,
            payload: payload.to_vec(),
        };
        let h264_idr = [0x65, 0x88, 0x84];
        let h264_p = [0x41, 0x9a, 0x01];

        // Establish healthy 720p playback first.
        active_720
            .reorder
            .insert(h264_pkt(100, 1, 90, &h264_idr), t0_std);
        let (r0, _) = active_720.reorder.ready(t0_std);
        let (p0, _) = active_720.push_ordered(Codec::H264, &r0[0].packet(), false);
        assert!(p0.frame.is_some_and(|f| f.keyframe));
        active_720.keyframe_queued = true;

        // 1. 720p remains visible while 1080p's first keyframe is lost (only non-keyframe P-frames arrive).
        candidates.admit(
            200,
            Codec::H264,
            h264_pkt(200, 10, 900, &h264_p),
            t0,
            t0_std,
        );
        assert!(
            candidates
                .drain_promoted(&streamer, Duration::from_millis(50), t0_std, Some)
                .is_none(),
            "non-keyframe packet on candidate must not switch"
        );
        // Keyframe request for candidate fires once, then obeys cooldown.
        assert_eq!(candidates.next_keyframe_requests(t0), vec![200]);
        assert!(
            candidates
                .next_keyframe_requests(t0 + Duration::from_millis(50))
                .is_empty()
        );
        assert_eq!(
            candidates.next_keyframe_requests(t0 + KEYFRAME_REQUESTS),
            vec![200]
        );
        // 720p continues delivering frames cleanly without reset.
        active_720
            .reorder
            .insert(h264_pkt(100, 2, 180, &h264_p), t0_std);
        let (r1, _) = active_720.reorder.ready(t0_std);
        let (p1, _) = active_720.push_ordered(Codec::H264, &r1[0].packet(), true);
        assert!(p1.frame.is_some_and(|f| !f.keyframe));

        // Failed DAVE decryption on candidate keyframe must NOT promote.
        candidates.admit(
            200,
            Codec::H264,
            h264_pkt(200, 11, 990, &h264_idr),
            t0 + Duration::from_millis(20),
            t0_std,
        );
        assert!(
            candidates
                .drain_promoted(&streamer, Duration::from_millis(50), t0_std, |_| None)
                .is_none()
        );

        // 2. Valid decrypted 1080p keyframe arrives -> promotes cleanly!
        candidates.admit(
            200,
            Codec::H264,
            h264_pkt(200, 12, 1080, &h264_idr),
            t0 + Duration::from_millis(40),
            t0_std,
        );
        let promoted = candidates
            .drain_promoted(&streamer, Duration::from_millis(50), t0_std, Some)
            .expect("valid decrypted 1080p IDR promotes");
        assert_eq!(promoted.ssrc, 200);
        assert_eq!(promoted.codec, Codec::H264);
        assert!(promoted.video.keyframe_queued);
        assert_eq!(candidates.len(), 0);
        streamer.select_layer(promoted.ssrc);

        // 3. Old-layer packets arriving after switching are neither fallback nor upgrade.
        assert!(!streamer.is_higher_quality_layer(100));
        assert!(!should_switch_video_ssrc(
            true,
            true,
            true,
            Duration::from_millis(20)
        ));

        // 4. Rapid downscale (1080p goes quiet -> fallback to 720p) and upscale back to 1080p.
        assert!(should_switch_video_ssrc(
            true,
            false,
            true,
            SIMULCAST_SWITCH_GAP
        ));
        streamer.select_layer(100);
        assert!(streamer.is_higher_quality_layer(200));

        // 5. Candidate never produces a valid keyframe -> expires cleanly after CANDIDATE_TIMEOUT.
        candidates.admit(
            200,
            Codec::H264,
            h264_pkt(200, 30, 3000, &h264_p),
            t0,
            t0_std,
        );
        assert_eq!(candidates.len(), 1);
        candidates.prune(&streamer, t0 + CANDIDATE_TIMEOUT);
        assert_eq!(candidates.len(), 0);

        // 6. Old layer disappears before candidate is ready -> fallback reuses staged candidate state.
        candidates.admit(
            200,
            Codec::H264,
            h264_pkt(200, 40, 4000, &h264_p),
            t0,
            t0_std,
        );
        assert!(candidates.take(200).is_some());
        assert_eq!(candidates.len(), 0);

        // 7. Candidate SSRC changes repeatedly -> pool remains strictly bounded at MAX_CANDIDATE_LAYERS.
        streamer.learn(
            12,
            &json!({
                "video_ssrc": 100,
                "streams": [
                    {"type":"video","ssrc":100,"active":true,"quality":50},
                    {"type":"video","ssrc":201,"active":true,"quality":80},
                    {"type":"video","ssrc":202,"active":true,"quality":90},
                    {"type":"video","ssrc":203,"active":true,"quality":100}
                ]
            }),
        );
        streamer.select_layer(100);
        candidates.admit(201, Codec::H264, h264_pkt(201, 1, 90, &h264_p), t0, t0_std);
        candidates.admit(
            202,
            Codec::H264,
            h264_pkt(202, 1, 90, &h264_p),
            t0 + Duration::from_millis(10),
            t0_std,
        );
        candidates.admit(
            203,
            Codec::H264,
            h264_pkt(203, 1, 90, &h264_p),
            t0 + Duration::from_millis(20),
            t0_std,
        );
        assert_eq!(candidates.len(), MAX_CANDIDATE_LAYERS);
        assert!(!candidates.contains(201), "oldest candidate evicted");
        assert!(candidates.contains(202) && candidates.contains(203));

        // 8. Codec usability checks across H264, H265, AV1, VP8 + independent second stream isolation.
        let hevc_idr = [0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaf];
        let hevc_non_first = [0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x00];
        assert!(is_usable_switch_keyframe(Codec::H265, true, &hevc_idr));
        assert!(!is_usable_switch_keyframe(
            Codec::H265,
            true,
            &hevc_non_first
        ));
        let av1_key = [(1 << 3) | 2, 2, 0x00, 0x00, (6 << 3) | 2, 2, 0x00, 0x11];
        let av1_inter = [(6 << 3) | 2, 2, 0x20, 0x22];
        assert!(is_usable_switch_keyframe(Codec::Av1, false, &av1_key));
        assert!(!is_usable_switch_keyframe(Codec::Av1, false, &av1_inter));
        assert!(is_usable_switch_keyframe(Codec::Vp8, true, &[0x10]));
        assert!(!is_usable_switch_keyframe(Codec::Vp8, false, &[0x11]));

        // Two simultaneous streams: stream B stays completely independent of stream A switching.
        let mut candidates_b = CandidatePool::default();
        assert_eq!(candidates_b.len(), 0);
        candidates_b.clear();
        assert_eq!(candidates.len(), MAX_CANDIDATE_LAYERS);
    }

    #[test]
    fn hevc_repair_survives_lost_replies_on_a_slow_link() {
        check_hevc_repair(Duration::from_millis(167), 2, REPAIR_TICK);
        check_hevc_repair(Duration::from_millis(149), 3, REPAIR_TICK);
        check_hevc_repair(Duration::from_millis(149), 3, Duration::from_micros(15_625));
    }

    fn check_hevc_repair(latency: Duration, lost_replies: usize, timer_step: Duration) {
        let mut rtt = RttTracker::default();
        rtt.observe(latency);
        let start = std::time::Instant::now();
        let fragment = |sequence, flags: u8| rtp::Held {
            payload_type: rtp::H265,
            marker: flags == 0x40,
            sequence,
            timestamp: 9000,
            ssrc: 11,
            payload: vec![49 << 1, 1, flags | 19, 0x80],
        };
        let mut reorder = rtp::Reorder::default();
        let mut assembler = Assembler::new(Codec::H265);
        reorder.insert(fragment(1, 0x80), start);
        reorder.insert(fragment(3, 0x40), start);
        let mut requests = Vec::new();
        let mut reply = None;
        for tick in 0..140 {
            let now = start + timer_step * tick;
            if reply.is_some_and(|at| now >= at) {
                assert_eq!(reorder.insert(fragment(2, 0), now), rtp::Arrival::Recovered);
                let (sample, count) = reorder.take_recovery_sample().unwrap();
                rtt.observe_recovery(sample, count);
                assert_eq!(rtt.srtt, Some(latency));
                reply = None;
            }
            let (ready, lost) = reorder.ready_for_playback_with(now, rtt.repair_window());
            assert_eq!(
                lost,
                0,
                "gave up at {:?}, NACKs at {requests:?}",
                now - start
            );
            for packet in ready {
                if let Some(frame) = assembler.push(&packet.packet()).frame {
                    assert!(frame.keyframe);
                    assert!((lost_replies + 1..=4).contains(&requests.len()));
                    assert!(requests[1] - requests[0] >= latency);
                    assert!(now - start < Duration::from_millis(420));
                    return;
                }
            }
            let missing = rtt.nacks(&mut reorder, now, rtt.repair_window());
            if !missing.is_empty() {
                assert_eq!(missing, [2]);
                requests.push(now - start);
                if requests.len() == lost_replies + 1 {
                    reply = Some(now + latency);
                }
            }
        }
        panic!("the repaired HEVC keyframe never reached the decoder");
    }

    #[test]
    fn slow_rtx_can_outgrow_the_heartbeat_estimate_without_inflating_it() {
        let mut rtt = RttTracker::default();
        rtt.observe(Duration::from_millis(90));
        let latency = Duration::from_millis(167);
        rtt.observe_recovery(latency, 2);
        assert_eq!(rtt.ms(), 90);
        assert!(rtt.nack_retry() > latency);
        assert!(rtt.repair_window() > latency * 2);
        rtt.observe_recovery(latency, 1);
        assert!(rtt.ms() > 90);
        assert!(rtt.nack_retry() < latency);
    }

    #[test]
    fn rtt_tracker_and_keyframe_generation_filter_behave_cleanly() {
        let mut rtt = RttTracker::default();
        assert_eq!(rtt.repair_window(), Duration::from_millis(180));
        assert_eq!(rtt.nack_retry(), Duration::from_millis(45));
        assert_eq!(rtt.soft_pli_cooldown(), SOFT_PLI_COOLDOWN);

        rtt.observe(Duration::from_millis(90));
        assert_eq!(rtt.ms(), 90);
        assert_eq!(rtt.repair_window(), Duration::from_millis(300));
        assert_eq!(rtt.nack_retry(), Duration::from_millis(100));
        assert_eq!(rtt.soft_pli_cooldown(), Duration::from_millis(570));

        // High RTT caps cleanly.
        let mut slow = RttTracker::default();
        slow.observe(Duration::from_millis(400));
        assert_eq!(slow.repair_window(), Duration::from_millis(460));
        assert_eq!(slow.nack_retry(), Duration::from_millis(180));
        assert_eq!(slow.soft_pli_cooldown(), Duration::from_millis(1000));

        // Stale pre-IDR request (gen 4 -> encoded 5) is ignored once gen 5 is queued.
        assert!(!should_accept_generation_request(0, 0));
        assert!(should_accept_generation_request(1, 0));
        assert!(!should_accept_generation_request(5, 5));
        assert!(should_accept_generation_request(6, 5));
    }

    #[test]
    fn startup_video_timeout_reasserts_without_audio_and_escalates_to_rewatch() {
        assert!(!should_reassert_startup_sink(
            true,
            false,
            false,
            STARTUP_SINK_REASSERT_INTERVAL
        ));
        assert!(!should_reassert_startup_sink(
            false,
            true,
            false,
            STARTUP_SINK_REASSERT_INTERVAL
        ));
        assert!(!should_reassert_startup_sink(
            false,
            false,
            true,
            STARTUP_SINK_REASSERT_INTERVAL
        ));
        assert!(!should_reassert_startup_sink(
            false,
            false,
            false,
            STARTUP_SINK_REASSERT_INTERVAL - Duration::from_millis(1)
        ));
        assert!(should_reassert_startup_sink(
            false,
            false,
            false,
            STARTUP_SINK_REASSERT_INTERVAL
        ));
        assert!(
            stream_session_ended(&anyhow::Error::new(StartupVideoTimeout)),
            "startup video timeout must escalate to rewatch instead of reusing a stale StreamServer"
        );
    }

    #[test]
    fn active_media_sink_reassert_ignores_clean_static_screen_with_audio() {
        let five_s = Duration::from_secs(5);
        // Clean already-decoded static screen with audio/SR must NOT escalate to reconnect.
        assert!(!should_reassert_active_media_sink(
            false, true, true, false, true, five_s
        ));
        // Before first picture (startup with audio only) MUST escalate.
        assert!(should_reassert_active_media_sink(
            false, true, false, false, true, five_s
        ));
        // Mid-recovery stall (decoded before, lost video during recovery) MUST escalate.
        assert!(should_reassert_active_media_sink(
            false, true, true, true, true, five_s
        ));
        // Paused stream never escalates.
        assert!(!should_reassert_active_media_sink(
            true, true, false, true, true, five_s
        ));
    }

    #[test]
    fn vp8_gates_post_loss_inter_frames_and_multislice_idr_requires_first_slice() {
        // 1. VP8 post-loss inter-frames must be gated behind a clean keyframe.
        let mut vp8 = Video {
            reorder: rtp::Reorder::default(),
            assembler: Assembler::new(Codec::Vp8),
            keyframe_queued: false,
            reported: (0, 0),
        };
        let mut pktz = Packetizer::new(22, Codec::Vp8);
        // Byte 0 bit 0 == 0 is a VP8 keyframe; bit 0 == 1 is an inter-frame.
        let vp8_key = [0x10u8, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00];
        let vp8_inter = [0x11u8, 0x02, 0x03, 0x04];
        let p0 = pktz.packets(&vp8_key, 90, true);
        let (first, _) = vp8.push_ordered(Codec::Vp8, &rtp::parse(&p0[0]).unwrap(), false);
        assert!(first.frame.is_some_and(|f| f.keyframe));
        vp8.assembler.confirm_keyframe();
        vp8.keyframe_queued = true;

        // Drop one inter-frame (gap in sequence numbers), then push another inter-frame with continue_now=false.
        let _dropped = pktz.packets(&vp8_inter, 180, false);
        let p2 = pktz.packets(&vp8_inter, 270, false);
        let (after_loss, _) = vp8.push_ordered(Codec::Vp8, &rtp::parse(&p2[0]).unwrap(), false);
        assert!(after_loss.lost);
        assert!(
            after_loss.frame.is_none(),
            "VP8 post-loss inter-frame must not be emitted before a clean keyframe"
        );
        assert!(vp8.assembler.is_waiting());

        // Clean VP8 keyframe resumes immediately.
        let p3 = pktz.packets(&vp8_key, 360, true);
        let (resumed, _) = vp8.push_ordered(Codec::Vp8, &rtp::parse(&p3[0]).unwrap(), false);
        assert!(resumed.frame.is_some_and(|f| f.keyframe));
        vp8.assembler.confirm_keyframe();
        assert!(!vp8.assembler.is_waiting());

        // 2. Truncated multi-slice H264/H265 IDRs (first_mb_in_slice > 0 / first_slice_segment_in_pic_flag == 0)
        // must fail starts_at_first_slice even when frame.keyframe == true.
        let truncated_h264_idr = [0, 0, 0, 1, 0x65, 0x00, 0x44];
        let complete_h264_idr = [0, 0, 0, 1, 0x65, 0x88, 0x44];
        assert!(!rtp::starts_at_first_slice(
            Codec::H264,
            &truncated_h264_idr
        ));
        assert!(rtp::starts_at_first_slice(Codec::H264, &complete_h264_idr));

        let truncated_h265_idr = [0, 0, 0, 1, 19 << 1, 1, 0x00, 0x44];
        let complete_h265_idr = [0, 0, 0, 1, 19 << 1, 1, 0x80, 0x44];
        assert!(!rtp::starts_at_first_slice(
            Codec::H265,
            &truncated_h265_idr
        ));
        assert!(rtp::starts_at_first_slice(Codec::H265, &complete_h265_idr));
    }

    #[tokio::test]
    async fn full_promotion_queue_keeps_old_frame_and_candidate_until_accepted() {
        let shared = Shared::new((0, 0));
        let (tx, rx) = frame_channel(1);
        let now = std::time::Instant::now();
        let old = ReceivedFrame {
            connection: 1,
            ssrc: 100,
            codec: Codec::H264,
            data: vec![1],
            timestamp: 10,
            keyframe: false,
            keyframe_gen: 1,
            received_at: now,
        };
        tx.try_send(old).ok().unwrap();
        let mut next = ProbingLayer::begin(
            PromotedCandidate {
                ssrc: 200,
                codec: Codec::H264,
                data: vec![2],
                timestamp: 12,
                video: Video {
                    reorder: Default::default(),
                    assembler: Assembler::new(Codec::H264),
                    keyframe_queued: true,
                    reported: (0, 0),
                },
            },
            |_, _| true,
            now,
        );
        next.ready = (&mut next.result).await.unwrap();
        assert!(!next.enqueue(&tx, &shared, 2).unwrap());
        assert_eq!(shared.queued_frames.load(Ordering::Relaxed), 0);
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)).unwrap().ssrc,
            100
        );
        assert!(next.enqueue(&tx, &shared, 2).unwrap());
        let received = rx.recv_timeout(Duration::from_millis(50)).unwrap();
        assert_eq!(
            (received.ssrc, received.data, received.keyframe_gen),
            (200, vec![2], 2)
        );
        drop(rx);
        next.ready = Some(vec![3]);
        assert!(next.enqueue(&tx, &shared, 3).is_err());
    }

    #[test]
    fn frame_waker_unblocks_waiting_receiver_immediately() {
        let (_tx, rx) = frame_channel(4);
        let waker = rx.waker();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            waker.wake();
        });
        let started = std::time::Instant::now();
        assert!(rx.recv_timeout(Duration::from_secs(2)).is_none());
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "frame waker must unblock recv_timeout immediately, took {:?}",
            started.elapsed()
        );
        thread.join().unwrap();
    }
}
