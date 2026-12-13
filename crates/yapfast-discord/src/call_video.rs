//! A call's camera video: this account's camera out, announced with op 12,
//! and everyone else's in, as op 15 asks for it. Sending and receiving work
//! as a Go Live stream's do (`stream_connection.rs`): the same packetizing,
//! resending on NACK, reassembly and keyframe requests, and DAVE.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::{sync::mpsc, time::Instant};

use crate::{
    congestion::Controller,
    rtp::{self, Assembler, Codec, Packetizer},
    stream_connection::{BURST, Frame, SEND_CODEC, pacing_rate, schedule, video_attributes},
    voice_connection::{Connection, send_json, send_udp},
};

/// How often a receiver may ask a sender for a keyframe.
const KEYFRAME_REQUESTS: Duration = Duration::from_millis(250);
/// How often a sender sends an RTCP sender report.
const SENDER_REPORTS: Duration = Duration::from_secs(1);
/// The most packets resent for one NACK.
const RESENDS: usize = 128;
/// Wait at least this long without primary camera packets before switching
/// a user's active decoder feed to a lower simulcast layer.
const ACTIVE_SWITCH_QUIET: Duration = Duration::from_millis(350);
const SIMULCAST_UPGRADE_POLL: Duration = Duration::from_secs(10);
/// Re-send op 15 + PLI/FIR if a wanted remote camera stays completely silent.
const SILENT_CAMERA_REASSERT: Duration = Duration::from_secs(3);
const DAVE_DROP_LOG_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_CAMERA_RTT: Duration = Duration::from_millis(60);
/// Downlink bandwidth estimate sent in RTCP REMB for active cameras.
const REMB_BITRATE: u64 = 20_000_000;
/// Discord reserves payload type 96 for bandwidth probe packets.
const PROBE_PAYLOAD_TYPE: u8 = 96;
/// How often an unrecognized video payload type or missing op 12 SSRC is logged.
const DIAGNOSTIC_LOG_INTERVAL: Duration = Duration::from_secs(5);
const MAX_UNKNOWN_SSRCS: usize = 16;

fn is_rtx_payload_type(payload_type: u8) -> bool {
    matches!(
        payload_type,
        rtp::H264_RTX | rtp::VP8_RTX | rtp::H265_RTX | rtp::AV1_RTX
    )
}
/// The camera's initial rate and cap, in bit/s.
const CAMERA_BITRATE: u32 = 2_500_000;
const ECHOED: usize = 4;
/// Bound paced camera packet backlog so fresh frames keep draining during
/// pacing bursts without growing latency unboundedly.
const MAX_CAMERA_PENDING_PACKETS: usize = 64;
/// Cooldown between queue-overflow keyframe requests to prevent keyframe storms
/// when REMB temporarily lowers camera bitrate.
const DROP_KEYFRAME_COOLDOWN_MS: u64 = 1_000;

fn camera_reassert_policy(
    user_has_emitted: bool,
    is_silent: bool,
    since_last_reassert: Duration,
    stuck_reasserts: u32,
) -> (bool, bool) {
    let interval = if user_has_emitted && is_silent {
        if stuck_reasserts == 0 {
            Duration::from_secs(6)
        } else {
            Duration::from_secs(15)
        }
    } else if stuck_reasserts >= 2 {
        Duration::from_secs(6)
    } else {
        SILENT_CAMERA_REASSERT
    };
    if since_last_reassert < interval {
        return (false, false);
    }
    let next_cycle = stuck_reasserts.saturating_add(1);
    let should_unsub = if user_has_emitted && is_silent {
        false
    } else if !user_has_emitted {
        next_cycle == 2 || next_cycle == 4
    } else {
        next_cycle == 3 || (next_cycle > 3 && next_cycle.is_multiple_of(6))
    };
    (true, should_unsub)
}

fn repair_window(round_trip: Duration) -> Duration {
    round_trip
        .saturating_mul(2)
        .saturating_add(Duration::from_millis(40))
        .clamp(Duration::from_millis(110), Duration::from_millis(260))
}

fn should_poll_upgrade(
    now: Instant,
    last_request: Instant,
    last_packet: Option<Instant>,
    fraction: u8,
) -> bool {
    now.duration_since(last_request) >= SIMULCAST_UPGRADE_POLL
        && last_packet.is_some_and(|at| now.duration_since(at) < Duration::from_secs(2))
        && fraction < 13 // Loss fraction in 1/256 units, below 5%.
}

/// The camera's frames on their way to the call, and what the call asks of
/// the encoder.
pub struct Camera {
    pub(crate) frames: mpsc::Receiver<Frame>,
    pub(crate) keyframe: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    pub(crate) size: (u32, u32),
    pub(crate) fps: u32,
}

/// Where the encoder sends the camera's frames.
pub struct CameraSender {
    frames: mpsc::Sender<Frame>,
    keyframe: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    started: std::time::Instant,
    last_drop_keyframe_ms: Arc<AtomicU64>,
}

impl CameraSender {
    /// Queues a frame. A full queue drops it and asks for a keyframe with a
    /// cooldown so pacing congestion cannot trigger a keyframe storm.
    pub fn send(&self, frame: Frame) {
        if self.frames.try_send(frame).is_err() {
            let now_ms = self
                .started
                .elapsed()
                .as_millis()
                .saturating_add(1)
                .min(u128::from(u64::MAX)) as u64;
            let last = self.last_drop_keyframe_ms.load(Ordering::Relaxed);
            if (last == 0 || now_ms.saturating_sub(last) >= DROP_KEYFRAME_COOLDOWN_MS)
                && self
                    .last_drop_keyframe_ms
                    .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                self.keyframe.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Whether the next frame should be a keyframe: at the start, after a
    /// dropped frame, or when someone watching asked.
    pub fn take_keyframe_request(&self) -> bool {
        self.keyframe.swap(false, Ordering::Relaxed)
    }

    /// The current network target, in the encoder's kbit/s.
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate.load(Ordering::Relaxed) / 1_000
    }
}

/// A camera's frames from the encoder to the call: `width` by `height` at
/// `fps`, in [`SEND_CODEC`].
pub fn camera(width: u32, height: u32, fps: u32) -> (CameraSender, Camera) {
    let (frames, receiver) = mpsc::channel(3);
    let keyframe = Arc::new(AtomicBool::new(true));
    let bitrate = Arc::new(AtomicU32::new(CAMERA_BITRATE));
    (
        CameraSender {
            frames,
            keyframe: keyframe.clone(),
            bitrate: bitrate.clone(),
            started: std::time::Instant::now(),
            last_drop_keyframe_ms: Arc::new(AtomicU64::new(0)),
        },
        Camera {
            frames: receiver,
            keyframe,
            bitrate,
            size: (width, height),
            fps,
        },
    )
}

/// Someone else's camera, whole frames as they sent them.
pub struct VideoFrame {
    pub user: u64,
    pub ssrc: u32,
    pub codec: Codec,
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub(crate) type VideoSink = Arc<OnceLock<Box<dyn Fn(VideoFrame) + Send + Sync>>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyframeRequest {
    Soft,
    Hard,
}

/// This account's camera, sending.
pub(crate) struct Sending {
    camera: Camera,
    packetizer: Packetizer,
    history: rtp::History,
    packets: u32,
    octets: u32,
    reported: Instant,
    pending: VecDeque<(Instant, Vec<u8>)>,
    timestamp: u32,
    needs_keyframe: bool,
    pacing: Controller,
    echoed: [Option<(u32, std::time::Instant)>; ECHOED],
    next_echo: usize,
}

pub(crate) enum SendWork {
    Frame(Frame),
    Packets,
    Closed,
}

impl Sending {
    pub fn new(camera: Camera, video: u32) -> Self {
        Self {
            camera,
            packetizer: Packetizer::new(video, SEND_CODEC),
            history: rtp::History::default(),
            packets: 0,
            octets: 0,
            reported: Instant::now() - SENDER_REPORTS,
            pending: VecDeque::new(),
            timestamp: 0,
            needs_keyframe: true,
            pacing: Controller::new(CAMERA_BITRATE.into()),
            echoed: [None; ECHOED],
            next_echo: 0,
        }
    }

    /// Announces the camera with op 12, as on a new connection.
    pub async fn announce(&mut self, connection: &mut Connection) -> Result<()> {
        self.packetizer = Packetizer::new(connection.video, SEND_CODEC);
        self.history = rtp::History::default();
        self.pending.clear();
        self.packets = 0;
        self.octets = 0;
        self.reported = Instant::now() - SENDER_REPORTS;
        self.echoed.fill(None);
        self.next_echo = 0;
        self.pacing = Controller::new(CAMERA_BITRATE.into());
        self.camera.bitrate.store(CAMERA_BITRATE, Ordering::Relaxed);
        self.needs_keyframe = true;
        self.camera.keyframe.store(true, Ordering::Relaxed);
        let (ssrc, video, rtx) = (connection.ssrc, connection.video, connection.rtx);
        send_json(
            &mut connection.ws,
            12,
            video_attributes(ssrc, video, rtx, self.camera.size, self.camera.fps),
        )
        .await
    }

    pub async fn next(&mut self) -> SendWork {
        if let Some(&(due, _)) = self.pending.front() {
            if due <= Instant::now() {
                return SendWork::Packets;
            }
            if self.pending.len() < MAX_CAMERA_PENDING_PACKETS {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(due) => SendWork::Packets,
                    frame = self.camera.frames.recv() => {
                        frame.map_or(SendWork::Closed, SendWork::Frame)
                    }
                }
            } else {
                tokio::time::sleep_until(due).await;
                SendWork::Packets
            }
        } else {
            self.camera
                .frames
                .recv()
                .await
                .map_or(SendWork::Closed, SendWork::Frame)
        }
    }

    pub fn send(&mut self, connection: &mut Connection, frame: Frame) {
        if self.needs_keyframe && !frame.keyframe {
            return;
        }
        let Some(payload) = connection.dave.encrypt(SEND_CODEC, &frame.data) else {
            self.needs_keyframe = true;
            self.camera.keyframe.store(true, Ordering::Relaxed);
            return;
        };
        self.needs_keyframe = false;
        let packets = self
            .packetizer
            .packets(&payload, frame.timestamp, frame.keyframe);
        let bytes = packets.iter().map(Vec::len).sum();
        let rate = pacing_rate(self.pacing.target(), bytes, self.camera.fps);
        let now = Instant::now();
        let start_at = self.pending.back().map_or(now, |&(due, _)| due.max(now));
        self.pending.extend(schedule(start_at, packets, rate));
        self.timestamp = frame.timestamp;
    }

    pub async fn send_due(&mut self, connection: &mut Connection) -> Result<()> {
        let now = Instant::now();
        // Leave room for microphone and receive work when several packets become due together.
        for _ in 0..BURST {
            if self.pending.front().is_none_or(|&(due, _)| due > now) {
                break;
            }
            let Some((_, mut packet)) = self.pending.pop_front() else {
                break;
            };
            self.history.remember(&packet);
            let clear = rtp::rtp_clear_len(&packet).unwrap_or(packet.len());
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add((packet.len() - clear) as u32);
            connection.transport.seal(&mut packet, clear)?;
            send_udp(&connection.udp, &packet).await?;
            self.pacing.sent(std::time::Instant::now(), packet.len());
        }
        if self.packets > 0 && self.reported.elapsed() >= SENDER_REPORTS {
            self.reported = Instant::now();
            let mut report = rtp::sender_report(
                connection.video,
                std::time::SystemTime::now(),
                self.timestamp,
                self.packets,
                self.octets,
            );
            if let Some(&(_, middle)) = rtp::sender_reports(&report).first() {
                self.echoed[self.next_echo] = Some((middle, std::time::Instant::now()));
                self.next_echo = (self.next_echo + 1) % ECHOED;
            }
            connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
            send_udp(&connection.udp, &report).await?;
        }
        Ok(())
    }

    /// Answers RTCP about the camera: resends what was lost, and passes a
    /// keyframe request to the encoder.
    pub async fn feedback(&mut self, connection: &mut Connection, rtcp: &[u8]) -> Result<()> {
        if rtp::wants_keyframe(rtcp) {
            self.camera.keyframe.store(true, Ordering::Relaxed);
        }
        self.retarget(rtcp, connection.video);
        for lost in rtp::nacked(rtcp, connection.video)
            .into_iter()
            .take(RESENDS)
        {
            let Some(mut again) = self
                .history
                .get(lost)
                .and_then(|original| self.packetizer.retransmit(original, connection.rtx))
            else {
                continue;
            };
            let clear = rtp::rtp_clear_len(&again).unwrap_or(again.len());
            connection.transport.seal(&mut again, clear)?;
            send_udp(&connection.udp, &again).await?;
            self.pacing.sent(std::time::Instant::now(), again.len());
        }
        Ok(())
    }

    fn retarget(&mut self, rtcp: &[u8], video: u32) {
        if let Some(estimate) = rtp::bandwidth_estimate(rtcp, video) {
            self.pacing.set_estimate(estimate);
        }
        if let Some(reception) = rtp::reception(rtcp, video) {
            let now = std::time::Instant::now();
            let trip = self.echoed.iter().flatten().find_map(|&(middle, sent)| {
                (reception.last_report != 0 && middle == reception.last_report)
                    .then(|| rtp::round_trip(sent, now, reception.delay))
                    .flatten()
            });
            self.pacing.report(now, trip, &reception);
        }
        self.camera
            .bitrate
            .store(self.pacing.target() as u32, Ordering::Relaxed);
    }

    /// Forces the next outgoing camera frame to be a keyframe (e.g. after DAVE epoch change).
    pub fn request_keyframe(&mut self) {
        self.needs_keyframe = true;
        self.camera.keyframe.store(true, Ordering::Relaxed);
    }

    /// Tells the call the camera stopped: no video SSRC, and no streams.
    pub async fn clear(connection: &mut Connection) -> Result<()> {
        send_json(
            &mut connection.ws,
            12,
            json!({"audio_ssrc": connection.ssrc, "video_ssrc": 0, "rtx_ssrc": 0, "streams": []}),
        )
        .await
    }
}

/// One person's camera on its way to whole frames.
struct Incoming {
    user: u64,
    rtx: Option<u32>,
    primary: bool,
    quality: u64,
    reorder: rtp::Reorder,
    assembler: Option<Assembler>,
    asked_quality: u8,
    needs_pli: bool,
    soft_pli: bool,
    fir_seq: u8,
    asked: Instant,
    subscribed_at: Option<Instant>,
    last_reassert: Instant,
    last_received: Option<Instant>,
    last_emitted: Option<Instant>,
    has_emitted: bool,
    packets_seen: u64,
    frames_emitted: u64,
    last_payload_type: u8,
    stuck_reasserts: u32,
    unknown_pt_logged: Option<(u8, Instant)>,
    dave_drops: u32,
    last_dave_log: Option<Instant>,
    reported: Option<(u32, u32)>,
    last_report: Option<(u32, std::time::Instant)>,
    report_sent: Instant,
}

/// Everyone else's cameras: who films on which SSRC, what Yapfast asked for,
/// and the frames on their way.
pub(crate) struct Receiving {
    /// By video SSRC (including simulcast fallback layers).
    incoming: HashMap<u32, Incoming>,
    /// Last primary `(media, rtx)` SSRC pair seen when Discord marked a camera's
    /// streams inactive with `video_ssrc == 0` (e.g., sender paused encoding while
    /// all viewers were minimized/occluded). Re-requested in op 15 and woken on arrival.
    dormant: HashMap<u64, (u32, Option<u32>)>,
    /// Active SSRC currently supplying each filming user's video frames.
    active: HashMap<u64, u32>,
    /// The quality asked for each person's camera, 0 to 100, and the
    /// pixels it shows at.
    wants: HashMap<u64, (u8, u32)>,
    /// When a wanted user started lacking an active `incoming` entry and when last logged.
    missing_wants: HashMap<u64, (Instant, Option<Instant>)>,
    /// Recent non-Opus video packets whose SSRC wasn't matched to any `incoming` entry.
    unknown_ssrcs: HashMap<u32, (u8, u64)>,
    repair_window: Duration,
    last_upgrade_request: Instant,
    frames: VideoSink,
}

impl Receiving {
    pub fn new(frames: VideoSink) -> Self {
        Self {
            incoming: HashMap::new(),
            dormant: HashMap::new(),
            active: HashMap::new(),
            wants: HashMap::new(),
            missing_wants: HashMap::new(),
            unknown_ssrcs: HashMap::new(),
            repair_window: repair_window(DEFAULT_CAMERA_RTT),
            last_upgrade_request: Instant::now(),
            frames,
        }
    }

    /// A new connection: SSRCs start over, and are announced again.
    pub fn reset(&mut self) {
        self.incoming.clear();
        self.dormant.clear();
        self.active.clear();
        self.missing_wants.clear();
        self.unknown_ssrcs.clear();
        self.repair_window = repair_window(DEFAULT_CAMERA_RTT);
        self.last_upgrade_request = Instant::now();
    }

    /// Re-arms keyframe requests and stall timers after a voice WebSocket `op 7` resume.
    pub fn on_resumed(&mut self) {
        let now = Instant::now();
        for incoming in self.incoming.values_mut() {
            if incoming.asked_quality > 0 {
                incoming.needs_pli = true;
                incoming.asked = now - KEYFRAME_REQUESTS;
                incoming.subscribed_at = Some(now);
                incoming.last_reassert = now;
            }
        }
    }

    pub fn set_round_trip(&mut self, round_trip: Duration) {
        self.repair_window = repair_window(round_trip);
    }

    /// Records RTCP sender reports for incoming camera SSRCs so receiver
    /// reports carry accurate DLSR feedback.
    pub fn sender_reports(&mut self, rtcp: &[u8]) {
        let now = std::time::Instant::now();
        for (sender, middle) in rtp::sender_reports(rtcp) {
            if let Some(incoming) = self.incoming.get_mut(&sender) {
                incoming.last_report = Some((middle, now));
            }
        }
    }

    /// Learns who films on which SSRC from op 12; a zero video SSRC means
    /// their camera stopped. Says whether op 15 should be sent again.
    pub fn learn(&mut self, op: u64, data: &Value) -> bool {
        if op != 12 {
            return false;
        }
        let Some(user) = data["user_id"]
            .as_str()
            .and_then(|id| id.parse::<u64>().ok())
            .or_else(|| data["user_id"].as_u64())
        else {
            return false;
        };
        // Audio-only op 12 updates that omit both `video_ssrc` and `streams`
        // must not erase an active camera subscription.
        if data.get("video_ssrc").is_none() && data.get("streams").is_none() {
            return false;
        }
        let ssrc = |value: &Value| {
            value
                .as_u64()
                .filter(|&ssrc| ssrc != 0)
                .map(|ssrc| ssrc as u32)
        };
        let top_video = ssrc(&data["video_ssrc"]);
        let top_rtx = ssrc(&data["rtx_ssrc"]);
        let mut layers: Vec<(u32, Option<u32>, u64, bool)> = Vec::new();
        let mut inactive_layers: Vec<(u32, Option<u32>, u64, bool)> = Vec::new();
        if let Some(streams) = data["streams"].as_array() {
            for stream in streams {
                let Some(media) = ssrc(&stream["ssrc"]) else {
                    continue;
                };
                let is_video = match stream["type"].as_str() {
                    Some(kind) => matches!(kind, "video" | "screen"),
                    None => {
                        stream.get("rid").is_some()
                            || stream.get("quality").is_some()
                            || stream.get("max_resolution").is_some()
                    }
                };
                if !is_video {
                    continue;
                }
                let quality = stream["quality"].as_u64().unwrap_or(0);
                let active_flag = stream["active"] == true;
                // RTX follows the video SSRC when the stream doesn't say.
                let rtx = ssrc(&stream["rtx_ssrc"])
                    .or_else(|| (Some(media) == top_video).then_some(top_rtx).flatten())
                    .unwrap_or_else(|| media.wrapping_add(1));
                if stream["active"] == false {
                    inactive_layers.push((media, Some(rtx), quality, false));
                } else {
                    layers.push((media, Some(rtx), quality, active_flag));
                }
            }
        }
        // Keep inactive simulcast layers as fallback candidates while the camera
        // itself is active (`video_ssrc != 0` or another active stream exists),
        // but still treat `video_ssrc == 0` with only inactive layers as camera off
        // in `incoming` (remembering the top inactive SSRC in `dormant` so `plan_ask`
        // can wake a paused camera when the user is still wanted).
        if top_video.is_some() || !layers.is_empty() {
            layers.extend(inactive_layers);
            self.dormant.remove(&user);
        } else if let Some((media, rtx, _, _)) = inactive_layers
            .iter()
            .copied()
            .max_by_key(|&(_, _, quality, _)| quality)
        {
            self.dormant.insert(user, (media, rtx));
        } else {
            self.dormant.remove(&user);
        }
        if layers.is_empty()
            && let Some(video) = top_video
        {
            let rtx = top_rtx.unwrap_or_else(|| video.wrapping_add(1));
            layers.push((video, Some(rtx), 100, true));
        }
        if layers.is_empty() {
            let had = self.incoming.values().any(|incoming| incoming.user == user);
            self.incoming.retain(|_, incoming| incoming.user != user);
            self.active.remove(&user);
            if had {
                tracing::info!(
                    user,
                    dormant = ?self.dormant.get(&user).copied(),
                    "remote camera cleared by op 12"
                );
            }
            return false;
        }
        self.missing_wants.remove(&user);
        let primary_ssrc = layers
            .iter()
            .copied()
            .max_by_key(|&(media, _, quality, active_flag)| {
                (
                    active_flag,
                    quality,
                    Some(media) == top_video,
                    self.active.get(&user).copied() == Some(media),
                )
            })
            .map(|(media, _, _, _)| media);
        let new_set: HashMap<u32, (Option<u32>, bool, u64)> = layers
            .into_iter()
            .map(|(media, rtx, quality, _)| (media, (rtx, Some(media) == primary_ssrc, quality)))
            .collect();
        let unchanged = self
            .incoming
            .iter()
            .filter(|(_, incoming)| incoming.user == user)
            .count()
            == new_set.len()
            && new_set.iter().all(|(&media, &(rtx, primary, quality))| {
                self.incoming.get(&media).is_some_and(|incoming| {
                    incoming.user == user
                        && incoming.rtx == rtx
                        && incoming.primary == primary
                        && incoming.quality == quality
                })
            });
        if unchanged {
            return false;
        }
        self.incoming
            .retain(|ssrc, incoming| incoming.user != user || new_set.contains_key(ssrc));
        if self
            .active
            .get(&user)
            .is_some_and(|ssrc| !new_set.contains_key(ssrc))
        {
            self.active.remove(&user);
        }
        let past_asked = Instant::now() - KEYFRAME_REQUESTS;
        let past_report = Instant::now() - SENDER_REPORTS;
        let past_reassert = Instant::now() - SILENT_CAMERA_REASSERT;
        for (media, (rtx, primary, quality)) in new_set {
            // If another user previously held this media SSRC in dormant state, release it.
            self.dormant
                .retain(|&owner, &mut (dormant_ssrc, _)| owner == user || dormant_ssrc != media);
            let same_owner = self
                .incoming
                .get(&media)
                .is_some_and(|existing| existing.user == user);
            if same_owner {
                if let Some(existing) = self.incoming.get_mut(&media) {
                    existing.rtx = rtx;
                    existing.primary = primary;
                    existing.quality = quality;
                }
            } else {
                // SSRC reused by a different participant: wipe previous owner's active
                // mapping, reorder buffer, assembler, and recovery state completely so
                // the new participant cannot inherit stale frames.
                if let Some(previous) = self.incoming.remove(&media) {
                    if self.active.get(&previous.user) == Some(&media) {
                        self.active.remove(&previous.user);
                    }
                    tracing::info!(
                        ssrc = media,
                        previous_user = previous.user,
                        new_user = user,
                        "camera SSRC ownership changed; cleared previous participant state"
                    );
                }
                self.incoming.insert(
                    media,
                    Incoming {
                        user,
                        rtx,
                        primary,
                        quality,
                        reorder: rtp::Reorder::default(),
                        assembler: None,
                        asked_quality: 0,
                        needs_pli: true,
                        soft_pli: false,
                        fir_seq: 1,
                        asked: past_asked,
                        subscribed_at: None,
                        last_reassert: past_reassert,
                        last_received: None,
                        last_emitted: None,
                        has_emitted: false,
                        packets_seen: 0,
                        frames_emitted: 0,
                        last_payload_type: 0,
                        stuck_reasserts: 0,
                        unknown_pt_logged: None,
                        dave_drops: 0,
                        last_dave_log: None,
                        reported: None,
                        last_report: None,
                        report_sent: past_report,
                    },
                );
            }
            self.unknown_ssrcs.remove(&media);
        }
        tracing::info!(
            user,
            primary = ?primary_ssrc,
            layers = self.incoming.values().filter(|inc| inc.user == user).count(),
            wanted = self.wants.get(&user).map_or(0, |&(q, _)| q),
            "learned remote camera SSRCs from op 12"
        );
        true
    }

    /// Sets the quality asked for each person's camera; those left out get
    /// none.
    pub fn want(&mut self, wants: HashMap<u64, (u8, u32)>) {
        self.wants = wants;
    }

    pub fn request_keyframe(&mut self, user: u64, ssrc: u32, request: KeyframeRequest) {
        if self.active.get(&user) == Some(&ssrc)
            && let Some(incoming) = self.incoming.get_mut(&ssrc)
        {
            match request {
                KeyframeRequest::Soft => incoming.soft_pli = true,
                KeyframeRequest::Hard => {
                    if let Some(assembler) = incoming.assembler.as_mut() {
                        assembler.wait_for_keyframe();
                    }
                    incoming.needs_pli = true;
                }
            }
        }
    }

    /// Requests a fresh keyframe from every subscribed camera (for instance
    /// after a DAVE epoch transition updates media encryption keys).
    pub fn request_all_keyframes(&mut self) {
        let past_asked = Instant::now() - KEYFRAME_REQUESTS;
        for (&ssrc, incoming) in &mut self.incoming {
            if incoming.asked_quality > 0 || self.active.get(&incoming.user) == Some(&ssrc) {
                if let Some(assembler) = incoming.assembler.as_mut() {
                    assembler.wait_for_keyframe();
                }
                incoming.needs_pli = true;
                incoming.asked = past_asked;
            }
        }
    }

    /// Updates per-SSRC subscription state and builds the op 15 payload.
    pub fn plan_ask(&mut self) -> Value {
        let now = Instant::now();
        let mut asked = Map::new();
        let mut pixels = Map::new();
        self.active.retain(|user, _| {
            self.wants
                .get(user)
                .is_some_and(|&(quality, _)| quality > 0)
        });
        asked.insert("any".into(), json!(100));
        for (&ssrc, incoming) in &mut self.incoming {
            let (quality, shown) = self.wants.get(&incoming.user).copied().unwrap_or((0, 0));
            if quality == 0 {
                asked.insert(ssrc.to_string(), json!(0));
                incoming.asked_quality = 0;
                incoming.subscribed_at = None;
                incoming.last_received = None;
                incoming.last_emitted = None;
                incoming.has_emitted = false;
                incoming.packets_seen = 0;
                incoming.frames_emitted = 0;
                incoming.stuck_reasserts = 0;
                incoming.needs_pli = false;
                incoming.soft_pli = false;
                incoming.assembler = None;
                incoming.reorder.clear();
                incoming.reported = None;
            } else if incoming.primary {
                asked.insert(ssrc.to_string(), json!(quality));
                pixels.insert(ssrc.to_string(), json!(shown));
                if incoming.asked_quality == 0 {
                    // Fresh subscription starts from a keyframe, without tearing
                    // down already-active subscriptions on unrelated layout/join updates.
                    incoming.assembler = None;
                    incoming.reorder.clear();
                    incoming.reported = None;
                    incoming.last_received = None;
                    incoming.last_emitted = None;
                    incoming.has_emitted = false;
                    incoming.stuck_reasserts = 0;
                    incoming.needs_pli = true;
                    incoming.asked = now - KEYFRAME_REQUESTS;
                    incoming.subscribed_at = Some(now);
                    incoming.last_reassert = now;
                } else if quality > incoming.asked_quality {
                    incoming.needs_pli = true;
                }
                incoming.asked_quality = quality;
            } else {
                incoming.asked_quality = 0;
                if self.active.get(&incoming.user) != Some(&ssrc) {
                    incoming.needs_pli = false;
                }
            }
        }
        for (&user, &(quality, shown)) in &self.wants {
            if quality == 0 || self.incoming.values().any(|inc| inc.user == user) {
                continue;
            }
            if let Some(&(dormant_ssrc, _)) = self.dormant.get(&user) {
                asked.insert(dormant_ssrc.to_string(), json!(quality));
                pixels.insert(dormant_ssrc.to_string(), json!(shown));
            }
        }
        asked.insert("pixelCounts".into(), Value::Object(pixels));
        Value::Object(asked)
    }

    fn plan_unsub_users(&self, users: &[u64]) -> Option<Value> {
        let mut asked = Map::new();
        asked.insert("any".into(), json!(100));
        let mut any = false;
        for (&ssrc, incoming) in &self.incoming {
            if users.contains(&incoming.user) {
                asked.insert(ssrc.to_string(), json!(0));
                any = true;
            }
        }
        any.then_some(Value::Object(asked))
    }

    /// Asks the server for the cameras wanted, at their quality, and none
    /// of the others (op 15). Everything else, everyone's sound above all,
    /// is wanted in full: `any` covers every stream left unnamed, and 0
    /// stops one.
    pub async fn ask(&mut self, connection: &mut Connection) -> Result<()> {
        let payload = self.plan_ask();
        send_json(&mut connection.ws, 15, payload).await
    }

    /// Takes a received video packet, if it's a camera's.
    pub fn receive(
        &mut self,
        packet: &rtp::Packet<'_>,
        fallback_codec: Option<Codec>,
        now: Instant,
    ) -> bool {
        if packet.payload_type == PROBE_PAYLOAD_TYPE {
            return false;
        }
        let found = if self.incoming.contains_key(&packet.ssrc) {
            Some(packet.ssrc)
        } else {
            self.incoming
                .iter()
                .find(|(_, incoming)| incoming.rtx == Some(packet.ssrc))
                .map(|(&media, _)| media)
        };
        let ssrc = match found {
            Some(media) => media,
            None => {
                // First wake a remembered dormant SSRC pair directly so >=2 dormant
                // cameras can each resume as soon as their media/RTX packets arrive.
                let dormant_match = self.dormant.iter().find_map(|(&user, &(media, rtx))| {
                    let &(quality, _) = self.wants.get(&user)?;
                    if quality == 0 || packet.payload.is_empty() {
                        return None;
                    }
                    let is_media = packet.ssrc == media
                        && Codec::from_payload_type(packet.payload_type).is_some();
                    let is_rtx =
                        rtx == Some(packet.ssrc) && is_rtx_payload_type(packet.payload_type);
                    (is_media || is_rtx).then_some((user, media, rtx, quality))
                });
                if let Some((user, media, rtx, quality)) = dormant_match {
                    self.dormant.remove(&user);
                    self.incoming.insert(
                        media,
                        Incoming {
                            user,
                            rtx,
                            primary: true,
                            quality: 100,
                            reorder: rtp::Reorder::default(),
                            assembler: None,
                            asked_quality: quality,
                            needs_pli: true,
                            soft_pli: false,
                            fir_seq: 1,
                            asked: now - KEYFRAME_REQUESTS,
                            subscribed_at: Some(now),
                            last_reassert: now,
                            last_received: None,
                            last_emitted: None,
                            has_emitted: false,
                            packets_seen: 0,
                            frames_emitted: 0,
                            last_payload_type: packet.payload_type,
                            stuck_reasserts: 0,
                            unknown_pt_logged: None,
                            dave_drops: 0,
                            last_dave_log: None,
                            reported: None,
                            last_report: None,
                            report_sent: now - SENDER_REPORTS,
                        },
                    );
                    self.missing_wants.remove(&user);
                    self.unknown_ssrcs.remove(&media);
                    tracing::info!(
                        user,
                        ssrc = media,
                        payload_type = packet.payload_type,
                        "woke dormant remote camera SSRC"
                    );
                    media
                } else if !packet.payload.is_empty()
                    && Codec::from_payload_type(packet.payload_type).is_some()
                {
                    // If an op 12 was missed (for example across a voice WS resume) and
                    // exactly one wanted user has no SSRC yet, adopt a valid-codec video
                    // SSRC as a fallback; DAVE AEAD decryption still authenticates the sender.
                    let mut missing_users = self.wants.iter().filter_map(|(&user, &(q, _))| {
                        (q > 0 && !self.incoming.values().any(|inc| inc.user == user))
                            .then_some((user, q))
                    });
                    if let (Some((user, quality)), None) =
                        (missing_users.next(), missing_users.next())
                    {
                        let rtx = Some(packet.ssrc.wrapping_add(1));
                        self.incoming.insert(
                            packet.ssrc,
                            Incoming {
                                user,
                                rtx,
                                primary: true,
                                quality: 100,
                                reorder: rtp::Reorder::default(),
                                assembler: None,
                                asked_quality: quality,
                                needs_pli: true,
                                soft_pli: false,
                                fir_seq: 1,
                                asked: now - KEYFRAME_REQUESTS,
                                subscribed_at: Some(now),
                                last_reassert: now,
                                last_received: None,
                                last_emitted: None,
                                has_emitted: false,
                                packets_seen: 0,
                                frames_emitted: 0,
                                last_payload_type: packet.payload_type,
                                stuck_reasserts: 0,
                                unknown_pt_logged: None,
                                dave_drops: 0,
                                last_dave_log: None,
                                reported: None,
                                last_report: None,
                                report_sent: now - SENDER_REPORTS,
                            },
                        );
                        self.missing_wants.remove(&user);
                        self.unknown_ssrcs.remove(&packet.ssrc);
                        tracing::info!(
                            user,
                            ssrc = packet.ssrc,
                            payload_type = packet.payload_type,
                            "adopted unannounced remote camera SSRC"
                        );
                        packet.ssrc
                    } else {
                        if self.unknown_ssrcs.len() < MAX_UNKNOWN_SSRCS
                            || self.unknown_ssrcs.contains_key(&packet.ssrc)
                        {
                            let entry = self
                                .unknown_ssrcs
                                .entry(packet.ssrc)
                                .or_insert((packet.payload_type, 0));
                            entry.0 = packet.payload_type;
                            entry.1 = entry.1.saturating_add(1);
                        }
                        return false;
                    }
                } else {
                    if !packet.payload.is_empty()
                        && !is_rtx_payload_type(packet.payload_type)
                        && (self.unknown_ssrcs.len() < MAX_UNKNOWN_SSRCS
                            || self.unknown_ssrcs.contains_key(&packet.ssrc))
                    {
                        let entry = self
                            .unknown_ssrcs
                            .entry(packet.ssrc)
                            .or_insert((packet.payload_type, 0));
                        entry.0 = packet.payload_type;
                        entry.1 = entry.1.saturating_add(1);
                    }
                    return false;
                }
            }
        };
        let Some(candidate) = self.incoming.get(&ssrc) else {
            return false;
        };
        if self
            .wants
            .get(&candidate.user)
            .is_none_or(|&(quality, _)| quality == 0)
        {
            return true;
        }
        // Never feed RTX payload types arriving on a media SSRC into the assembler.
        if packet.ssrc == ssrc && is_rtx_payload_type(packet.payload_type) {
            return true;
        }
        let user = candidate.user;
        let current = self.active.get(&user).copied();
        let media_packet = packet.ssrc == ssrc && !packet.payload.is_empty();
        let current_alive = current
            .and_then(|previous| self.incoming.get(&previous))
            .is_some_and(|inc| {
                inc.last_received
                    .is_some_and(|at| now.duration_since(at) < ACTIVE_SWITCH_QUIET)
            });
        let current_preferred_or_equal = current
            .and_then(|previous| self.incoming.get(&previous))
            .is_some_and(|inc| {
                (inc.primary, inc.quality) >= (candidate.primary, candidate.quality)
            });
        if current != Some(ssrc) && (!media_packet || (current_alive && current_preferred_or_equal))
        {
            // RTX and padding can arrive after a layer switch; ignore lower/equal
            // layers while the current active layer is still delivering packets.
            return true;
        }
        let switch_now = current != Some(ssrc) && !current_alive;
        let held = if packet.ssrc == ssrc {
            rtp::Held::new(packet)
        } else if let Some(held) = rtp::Held::unwrap_rtx(packet, ssrc) {
            held
        } else {
            return true;
        };
        let Some(codec) = Codec::from_payload_type(held.payload_type) else {
            if let Some(inc) = self.incoming.get_mut(&ssrc) {
                inc.last_payload_type = held.payload_type;
                let should_log = inc.unknown_pt_logged.is_none_or(|(pt, at)| {
                    pt != held.payload_type || now.duration_since(at) >= DIAGNOSTIC_LOG_INTERVAL
                });
                if should_log && !held.payload.is_empty() {
                    inc.unknown_pt_logged = Some((held.payload_type, now));
                    tracing::warn!(
                        user,
                        ssrc,
                        payload_type = held.payload_type,
                        ?fallback_codec,
                        "ignoring remote camera RTP packet with unsupported payload type"
                    );
                }
            }
            return true;
        };
        if switch_now {
            self.active.insert(user, ssrc);
            if let Some(previous) = current.and_then(|previous| self.incoming.get_mut(&previous)) {
                previous.assembler = None;
                previous.reorder.clear();
                previous.reported = None;
                previous.needs_pli = false;
                previous.soft_pli = false;
            }
        }
        let Some(incoming) = self.incoming.get_mut(&ssrc) else {
            return true;
        };
        if incoming
            .assembler
            .as_ref()
            .is_none_or(|assembler| assembler.codec() != codec)
        {
            incoming.assembler = Some(Assembler::new(codec));
            incoming.needs_pli = true;
        }
        let pt = held.payload_type;
        let resyncs_before = incoming.reorder.resyncs();
        let arrival = incoming.reorder.insert(held, now.into_std());
        if media_packet && arrival == rtp::Arrival::New {
            incoming.last_received = Some(now);
            incoming.packets_seen = incoming.packets_seen.saturating_add(1);
            incoming.last_payload_type = pt;
        }
        if incoming.reorder.resyncs() != resyncs_before {
            incoming.reported = None;
            if let Some(assembler) = incoming.assembler.as_mut() {
                assembler.wait_for_keyframe();
            }
            incoming.needs_pli = true;
        }
        true
    }

    /// Puts frames together from what arrived, hands them on, asks again for
    /// what's missing, and sends receiver reports / REMB for active cameras.
    pub async fn repair(&mut self, connection: &mut Connection) -> Result<()> {
        let now = std::time::Instant::now();
        let async_now = Instant::now();
        let mut request_upgrade = false;
        let mut reassert_wants = false;
        let mut resub_users: Vec<u64> = Vec::new();
        // Track which filming users are actively receiving packets or emitting frames,
        // and each active SSRC's rank so a staged higher layer promotes cleanly on IDR.
        let mut user_last_received: HashMap<u64, Instant> = HashMap::new();
        let mut user_last_emitted: HashMap<u64, Instant> = HashMap::new();
        let mut active_ranks: HashMap<u64, (bool, u64)> = HashMap::new();
        for (&ssrc, incoming) in &self.incoming {
            if self.active.get(&incoming.user) == Some(&ssrc) {
                active_ranks.insert(incoming.user, (incoming.primary, incoming.quality));
            }
            if let Some(at) = incoming.last_received {
                user_last_received
                    .entry(incoming.user)
                    .and_modify(|latest| {
                        if at > *latest {
                            *latest = at;
                        }
                    })
                    .or_insert(at);
            }
            if let Some(at) = incoming.last_emitted {
                user_last_emitted
                    .entry(incoming.user)
                    .and_modify(|latest| {
                        if at > *latest {
                            *latest = at;
                        }
                    })
                    .or_insert(at);
            }
        }
        let mut superseded: Vec<u32> = Vec::new();
        self.missing_wants.retain(|user, _| {
            self.wants.get(user).is_some_and(|&(q, _)| q > 0)
                && !self.incoming.values().any(|inc| inc.user == *user)
        });
        for (&user, &(quality, _)) in &self.wants {
            if quality == 0 || self.incoming.values().any(|inc| inc.user == user) {
                continue;
            }
            let (since, last_log) = self.missing_wants.entry(user).or_insert((async_now, None));
            if async_now.duration_since(*since) >= SILENT_CAMERA_REASSERT
                && last_log.is_none_or(|at| async_now.duration_since(at) >= DIAGNOSTIC_LOG_INTERVAL)
            {
                *last_log = Some(async_now);
                if self.dormant.contains_key(&user) {
                    reassert_wants = true;
                }
                tracing::info!(
                    user,
                    quality,
                    dormant = ?self.dormant.get(&user).copied(),
                    unknown_ssrcs = ?self.unknown_ssrcs,
                    dave = connection.dave.status(),
                    "wanted remote camera has no active op 12 SSRC yet"
                );
            }
        }
        for (&ssrc, incoming) in &mut self.incoming {
            let wanted_quality = self.wants.get(&incoming.user).map_or(0, |&(q, _)| q);
            let wanted = incoming.asked_quality > 0 || wanted_quality > 0;
            let mut is_active = self.active.get(&incoming.user) == Some(&ssrc);
            let mut send_pli = incoming.needs_pli;
            if let Some(assembler) = incoming.assembler.as_mut() {
                let codec = assembler.codec();
                let mut lost = false;
                let (ready, _) = incoming
                    .reorder
                    .ready_for_playback_with(now, self.repair_window);
                for held in ready {
                    let awaiting_keyframe = assembler.is_waiting();
                    let continue_now = is_active
                        && incoming.has_emitted
                        && matches!(codec, Codec::H264 | Codec::H265 | Codec::Av1);
                    let pushed = assembler.push_for_decryption(&held.packet(), continue_now);
                    lost |= pushed.lost;
                    let Some(frame) = pushed.frame else { continue };
                    let Some(data) = connection.dave.decrypt(incoming.user, frame.data) else {
                        incoming.dave_drops = incoming.dave_drops.saturating_add(1);
                        if incoming
                            .last_dave_log
                            .is_none_or(|at| async_now.duration_since(at) >= DAVE_DROP_LOG_INTERVAL)
                        {
                            incoming.last_dave_log = Some(async_now);
                            tracing::warn!(
                                user = incoming.user,
                                ssrc,
                                drops = incoming.dave_drops,
                                dave = connection.dave.status(),
                                reason = connection.dave.unreadable.as_deref().unwrap_or("unknown"),
                                "dropped remote camera frame during DAVE decrypt"
                            );
                        }
                        if continue_now && pushed.lost && incoming.dave_drops == 1 {
                            incoming.soft_pli = true;
                        } else {
                            assembler.wait_for_keyframe();
                            lost = true;
                        }
                        continue;
                    };
                    incoming.dave_drops = 0;
                    if pushed.lost
                        && !frame.keyframe
                        && matches!(codec, Codec::H264 | Codec::H265)
                        && !rtp::starts_at_first_slice(codec, &data)
                    {
                        incoming.soft_pli = true;
                        continue;
                    }
                    let keyframe =
                        frame.keyframe || codec == Codec::Av1 && rtp::av1_recovery_keyframe(&data);
                    if codec == Codec::Av1 && (awaiting_keyframe || pushed.lost) && !keyframe {
                        assembler.wait_for_keyframe();
                        lost = true;
                        continue;
                    }
                    if !is_active
                        && keyframe
                        && active_ranks
                            .get(&incoming.user)
                            .is_none_or(|&rank| (incoming.primary, incoming.quality) > rank)
                    {
                        if let Some(previous) = self.active.insert(incoming.user, ssrc) {
                            superseded.push(previous);
                        }
                        active_ranks.insert(incoming.user, (incoming.primary, incoming.quality));
                        is_active = true;
                    }
                    if is_active && let Some(sink) = self.frames.get() {
                        incoming.last_emitted = Some(async_now);
                        incoming.has_emitted = true;
                        incoming.stuck_reasserts = 0;
                        incoming.frames_emitted = incoming.frames_emitted.saturating_add(1);
                        if incoming.frames_emitted == 1 {
                            tracing::info!(
                                user = incoming.user,
                                ssrc,
                                ?codec,
                                keyframe,
                                packets = incoming.packets_seen,
                                "first remote camera frame delivered to decoder"
                            );
                        }
                        sink(VideoFrame {
                            user: incoming.user,
                            ssrc,
                            codec,
                            data,
                            keyframe,
                        });
                    }
                }
                let missing = incoming.reorder.to_ask(now);
                if !missing.is_empty() {
                    let mut request = rtp::nack(connection.ssrc, ssrc, &missing);
                    connection.transport.seal(&mut request, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &request).await?;
                }
                send_pli |= lost;
            }
            if wanted && incoming.asked_quality > 0 && incoming.primary {
                let user_has_emitted = user_last_emitted.contains_key(&incoming.user);
                let silent_since = user_last_received
                    .get(&incoming.user)
                    .copied()
                    .or(incoming.subscribed_at);
                let stalled_emit_since = user_last_emitted
                    .get(&incoming.user)
                    .copied()
                    .or(incoming.subscribed_at);
                let silent_threshold = if user_has_emitted {
                    Duration::from_secs(6)
                } else {
                    SILENT_CAMERA_REASSERT
                };
                let is_silent =
                    silent_since.is_some_and(|at| async_now.duration_since(at) >= silent_threshold);
                let is_stuck_no_frame = !is_silent
                    && stalled_emit_since
                        .is_some_and(|at| async_now.duration_since(at) >= SILENT_CAMERA_REASSERT);
                if is_silent || is_stuck_no_frame {
                    let (do_reassert, do_unsub) = camera_reassert_policy(
                        user_has_emitted,
                        is_silent,
                        async_now.duration_since(incoming.last_reassert),
                        incoming.stuck_reasserts,
                    );
                    if do_reassert {
                        incoming.last_reassert = async_now;
                        incoming.stuck_reasserts = incoming.stuck_reasserts.saturating_add(1);
                        send_pli = true;
                        reassert_wants = true;
                        if do_unsub && !resub_users.contains(&incoming.user) {
                            resub_users.push(incoming.user);
                        }
                        tracing::info!(
                            user = incoming.user,
                            ssrc,
                            asked_quality = incoming.asked_quality,
                            silent = is_silent,
                            unsub_resub = do_unsub,
                            packets = incoming.packets_seen,
                            emitted = incoming.frames_emitted,
                            last_pt = incoming.last_payload_type,
                            waiting = incoming
                                .assembler
                                .as_ref()
                                .is_some_and(Assembler::is_waiting),
                            cycle = incoming.stuck_reasserts,
                            dave_drops = incoming.dave_drops,
                            dave = connection.dave.status(),
                            "wanted remote camera not producing frames; reasserting op 15 and PLI/FIR"
                        );
                    }
                }
            }
            let ssrc_active_or_primary =
                incoming.primary || is_active || incoming.assembler.is_some();
            if (send_pli || incoming.soft_pli)
                && wanted
                && ssrc_active_or_primary
                && incoming.asked.elapsed() >= KEYFRAME_REQUESTS
            {
                incoming.asked = async_now;
                incoming.needs_pli = false;
                incoming.soft_pli = false;
                let mut pli = rtp::picture_loss(connection.ssrc, ssrc);
                connection.transport.seal(&mut pli, rtp::RTCP_CLEAR)?;
                send_udp(&connection.udp, &pli).await?;
                if send_pli {
                    let mut fir = rtp::full_intra_request(connection.ssrc, ssrc, incoming.fir_seq);
                    incoming.fir_seq = incoming.fir_seq.wrapping_add(1);
                    connection.transport.seal(&mut fir, rtp::RTCP_CLEAR)?;
                    send_udp(&connection.udp, &fir).await?;
                }
            } else if !wanted || !ssrc_active_or_primary {
                incoming.needs_pli = false;
                incoming.soft_pli = false;
            } else {
                incoming.needs_pli = send_pli;
            }
            if (incoming.asked_quality > 0 || is_active)
                && incoming.report_sent.elapsed() >= SENDER_REPORTS
                && let Some((highest, lost)) = incoming.reorder.counts()
            {
                incoming.report_sent = async_now;
                let previous = incoming.reported.replace((highest, lost));
                let (expected, missed) = previous.map_or((0, 0), |(prior_highest, prior_lost)| {
                    (
                        highest.wrapping_sub(prior_highest),
                        lost.saturating_sub(prior_lost),
                    )
                });
                let fraction =
                    (u64::from(missed) * 256 / u64::from(expected.max(1))).min(255) as u8;
                request_upgrade |= !incoming.primary
                    && u64::from(wanted_quality) > incoming.quality
                    && expected > 0
                    && is_active
                    && should_poll_upgrade(
                        async_now,
                        self.last_upgrade_request,
                        incoming.last_received,
                        fraction,
                    );
                let (middle, delay) = incoming.last_report.map_or((0, 0), |(middle, heard)| {
                    (middle, (heard.elapsed().as_secs_f64() * 65536.0) as u32)
                });
                let mut report = rtp::receiver_report_with_jitter(
                    connection.ssrc,
                    ssrc,
                    (highest, lost, fraction),
                    incoming.reorder.jitter(),
                    (middle, delay),
                );
                let remb = rtp::remb_packet(connection.ssrc, &[ssrc], REMB_BITRATE);
                report.extend_from_slice(&remb);
                if wanted
                    && (incoming.needs_pli
                        || incoming
                            .assembler
                            .as_ref()
                            .is_some_and(Assembler::is_waiting))
                {
                    report.extend_from_slice(&rtp::picture_loss(connection.ssrc, ssrc));
                }
                connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                send_udp(&connection.udp, &report).await?;
            }
        }
        for old_ssrc in superseded {
            if self.active.values().all(|&active| active != old_ssrc)
                && let Some(previous) = self.incoming.get_mut(&old_ssrc)
            {
                previous.assembler = None;
                previous.reorder.clear();
                previous.reported = None;
                previous.needs_pli = false;
                previous.soft_pli = false;
            }
        }
        if request_upgrade || reassert_wants {
            if request_upgrade {
                self.last_upgrade_request = async_now;
            }
            if !resub_users.is_empty()
                && let Some(unsub) = self.plan_unsub_users(&resub_users)
            {
                send_json(&mut connection.ws, 15, unsub).await?;
            }
            self.ask(connection).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sending_camera_drains_frames_under_backlog_cap_and_avoids_keyframe_storm() {
        use futures_util::FutureExt;

        let (sender, camera) = camera(1280, 720, 30);
        assert!(sender.take_keyframe_request());
        let mut sending = Sending::new(camera, 17);
        sender.send(Frame {
            data: Vec::new(),
            codec: SEND_CODEC,
            timestamp: 90,
            keyframe: true,
        });
        let start = Instant::now() + Duration::from_secs(1);
        let packets = vec![vec![0; 1200]; BURST + 1];
        let rate = pacing_rate(sending.pacing.target(), 1200 * packets.len(), 30);
        sending.pending.extend(schedule(start, packets, rate));
        assert!(
            sending
                .pending
                .iter()
                .take(BURST)
                .all(|&(due, _)| due == start)
        );
        assert!(sending.pending[BURST].0 > start);
        // Below MAX_CAMERA_PENDING_PACKETS, fresh frames are pulled while packets wait to pace out.
        assert!(matches!(
            sending.next().now_or_never(),
            Some(SendWork::Frame(frame)) if frame.timestamp == 90
        ));

        // Once pending reaches MAX_CAMERA_PENDING_PACKETS, backpressure waits for paced packets.
        while sending.pending.len() < MAX_CAMERA_PENDING_PACKETS {
            sending.pending.push_back((start, vec![0; 1200]));
        }
        sender.send(Frame {
            data: Vec::new(),
            codec: SEND_CODEC,
            timestamp: 180,
            keyframe: false,
        });
        assert!(sending.next().now_or_never().is_none());
        sending.pending[0].0 = Instant::now();
        assert!(matches!(sending.next().await, SendWork::Packets));
        sending.pending.clear();
        assert!(matches!(sending.next().await, SendWork::Frame(frame) if frame.timestamp == 180));

        // Simulate low REMB + 30 fps overflow burst: queue drops must not trigger a keyframe storm.
        sending.retarget(&rtp::remb_packet(42, &[17], 150_000), 17);
        assert!(sender.bitrate_kbps() <= 500);
        let mut keyframe_requests = 0u32;
        for i in 0..30u32 {
            sender.send(Frame {
                data: vec![0x41; 600],
                codec: SEND_CODEC,
                timestamp: i * 3000,
                keyframe: false,
            });
            if sender.take_keyframe_request() {
                keyframe_requests += 1;
            }
        }
        assert_eq!(
            keyframe_requests, 1,
            "drop cooldown must limit keyframe requests to 1 per cooldown window instead of every dropped frame"
        );
    }

    #[test]
    fn sending_camera_exposes_the_rtcp_bitrate_target_to_the_encoder() {
        let (sender, camera) = camera(1280, 720, 30);
        let mut sending = Sending::new(camera, 17);
        assert_eq!(sender.bitrate_kbps(), 2500);
        sending.retarget(&rtp::remb_packet(42, &[18], 900_000), 17);
        assert_eq!(sender.bitrate_kbps(), 2500);
        sending.retarget(&rtp::remb_packet(42, &[17], 900_000), 17);
        assert_eq!(sender.bitrate_kbps(), 900);
    }

    #[test]
    fn camera_repair_window_keeps_rtx_on_a_110ms_path() {
        let now = std::time::Instant::now();
        let mut reorder = rtp::Reorder::default();
        let packet = |sequence| rtp::Held {
            payload_type: rtp::H264,
            marker: true,
            sequence,
            timestamp: 0,
            ssrc: 101,
            payload: vec![0x65, 1],
        };

        let window = repair_window(Duration::from_millis(110));
        assert_eq!(window, Duration::from_millis(260));
        assert_eq!(repair_window(Duration::ZERO), Duration::from_millis(110));
        assert_eq!(repair_window(Duration::MAX), Duration::from_millis(260));
        assert_eq!(
            repair_window(Duration::from_millis(60)),
            Duration::from_millis(160)
        );
        reorder.insert(packet(1), now);
        reorder.insert(packet(3), now);
        assert_eq!(reorder.ready_for_playback_with(now, window).0.len(), 1);
        assert_eq!(reorder.to_ask(now), [2]);
        let after_rtt = now + Duration::from_millis(110);
        assert!(
            reorder
                .ready_for_playback_with(after_rtt, window)
                .0
                .is_empty()
        );
        assert_eq!(
            reorder.insert(packet(2), after_rtt),
            rtp::Arrival::Recovered
        );
        let (packets, skipped) = reorder.ready_for_playback_with(after_rtt, window);
        assert_eq!(
            (packets[0].sequence, packets[1].sequence, skipped),
            (2, 3, 0)
        );
        reorder.insert(packet(5), after_rtt);
        assert_eq!(
            reorder
                .ready_for_playback_with(after_rtt + window, window)
                .1,
            1
        );
    }

    #[test]
    fn camera_simulcast_upgrade_waits_for_stable_fallback() {
        let start = Instant::now();
        let due = start + SIMULCAST_UPGRADE_POLL;
        assert!(!should_poll_upgrade(start, start, Some(start), 0));
        assert!(!should_poll_upgrade(due, start, None, 0));
        assert!(!should_poll_upgrade(due, start, Some(start), 0));
        assert!(!should_poll_upgrade(due, start, Some(due), 13));
        assert!(should_poll_upgrade(due, start, Some(due), 12));
    }

    #[test]
    fn camera_simulcast_ignores_short_gaps_and_late_rtx_on_layer_switch() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(receiving.learn(
            12,
            &json!({"user_id":"7", "video_ssrc": 101, "streams": [
                {"type": "video", "ssrc": 101, "rtx_ssrc": 102, "active": true, "quality": 100},
                {"type": "video", "ssrc": 111, "rtx_ssrc": 112, "active": true, "quality": 50}
            ]})
        ));
        receiving.want(HashMap::from([(7, (100, 1280 * 720))]));
        let _ = receiving.plan_ask();
        let packet = |ssrc, payload_type, payload: &'static [u8]| rtp::Packet {
            payload_type,
            marker: true,
            sequence: 1,
            ssrc,
            timestamp: 0,
            payload,
        };
        let high = packet(101, rtp::H264, &[0x65, 1]);
        let low = packet(111, rtp::H264, &[0x65, 1]);
        let rtx = packet(102, rtp::H264_RTX, &[0, 1, 0x65, 1]);
        let now = Instant::now();
        assert!(receiving.receive(&high, None, now));
        assert!(receiving.receive(&low, None, now + Duration::from_millis(349)));
        assert_eq!(receiving.active[&7], 101);
        assert!(receiving.receive(&low, None, now + ACTIVE_SWITCH_QUIET));
        assert_eq!(receiving.active[&7], 111);
        assert!(receiving.incoming[&101].assembler.is_none());
        assert!(receiving.receive(&rtx, None, now + ACTIVE_SWITCH_QUIET));
        assert_eq!(receiving.active[&7], 111);
        // Returning primary packets while fallback 111 is still active must NOT
        // tear down 111's assembler until primary produces an IDR (or 111 goes quiet).
        let high_p = packet(101, rtp::H264, &[0x41, 0x9a]);
        assert!(receiving.receive(&high_p, None, now + ACTIVE_SWITCH_QUIET));
        assert_eq!(receiving.active[&7], 111);
        assert!(receiving.incoming[&111].assembler.is_some());
        assert!(receiving.incoming[&101].assembler.is_some());
        assert!(receiving.incoming[&101].needs_pli);
        // Once fallback 111 goes quiet, primary takes over immediately.
        assert!(receiving.receive(&high, None, now + ACTIVE_SWITCH_QUIET * 2));
        assert_eq!(receiving.active[&7], 101);
        assert!(receiving.incoming[&111].assembler.is_none());
    }

    #[test]
    fn learns_cameras_from_op_12_and_forgets_stopped_ones() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 101,
                    "streams": [{"type": "video", "rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true}]})
        ));
        assert_eq!(receiving.incoming[&101].rtx, Some(102));
        // Idempotent op 12 with the same streams must not demand another op 15.
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 101,
                    "streams": [{"type": "video", "rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true}]})
        ));
        // Simulcast op 12 registers all active layers and promotes highest quality as primary.
        assert!(receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 101,
                    "streams": [
                        {"type": "video", "rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true, "quality": 100},
                        {"type": "video", "rid": "50", "ssrc": 111, "rtx_ssrc": 112, "active": true, "quality": 50}
                    ]})
        ));
        assert!(receiving.incoming[&101].primary);
        assert!(!receiving.incoming[&111].primary);
        assert_eq!(receiving.incoming[&111].rtx, Some(112));
        assert!(receiving.learn(
            12,
            &json!({"user_id": "8", "audio_ssrc": 200, "video_ssrc": 201, "streams": []})
        ));
        assert_eq!(
            receiving.incoming[&201].rtx,
            Some(202),
            "RTX follows when unsaid"
        );
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 0, "streams": []})
        ));
        assert!(!receiving.incoming.contains_key(&101), "camera off");
        assert!(!receiving.incoming.contains_key(&111), "simulcast off");
        assert!(!receiving.learn(5, &json!({"user_id": "9", "ssrc": 300})));
    }

    #[test]
    fn re_asking_active_camera_keeps_assembler_and_stops_all_simulcast_layers_when_unwanted() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 101,
                    "streams": [
                        {"type": "video", "rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true, "quality": 100},
                        {"type": "video", "rid": "50", "ssrc": 111, "rtx_ssrc": 112, "active": true, "quality": 50}
                    ]})
        ));
        // Initial subscription: asks for primary layer and queues a PLI.
        receiving.want(HashMap::from([(7, (90, 896 * 504))]));
        let first = receiving.plan_ask();
        assert_eq!(first["101"], json!(90));
        assert_eq!(first["pixelCounts"]["101"], json!(896 * 504));
        assert!(first.get("111").is_none());
        assert!(receiving.incoming[&101].needs_pli);
        assert!(!receiving.incoming[&111].needs_pli);
        assert_eq!(receiving.incoming[&111].asked_quality, 0);

        // Simulate active decoding state; re-asking (e.g. another user joins or Go Live resizes)
        // must keep the assembler alive so the camera does not freeze waiting for an IDR frame.
        let entry = receiving.incoming.get_mut(&101).unwrap();
        entry.assembler = Some(Assembler::new(Codec::H264));
        entry.needs_pli = false;
        receiving.want(HashMap::from([(7, (90, 640 * 360))]));
        let update = receiving.plan_ask();
        assert_eq!(update["101"], json!(90));
        assert!(
            receiving.incoming[&101].assembler.is_some(),
            "active assembler must not be dropped when quality stays non-zero"
        );
        assert!(!receiving.incoming[&101].needs_pli);

        // Upgrading quality marks PLI for keyframe refresh while keeping the current assembler.
        receiving.want(HashMap::from([(7, (100, 1280 * 720))]));
        let upgrade = receiving.plan_ask();
        assert_eq!(upgrade["101"], json!(100));
        assert!(receiving.incoming[&101].assembler.is_some());
        assert!(receiving.incoming[&101].needs_pli);

        // Unwanted user clears both simulcast SSRCs (0) and tears down assembler.
        receiving.want(HashMap::new());
        let stopped = receiving.plan_ask();
        assert_eq!(stopped["101"], json!(0));
        assert_eq!(stopped["111"], json!(0));
        assert!(receiving.incoming[&101].assembler.is_none());
        assert_eq!(receiving.incoming[&101].asked_quality, 0);
    }

    #[test]
    fn request_keyframe_marks_active_camera_ssrc_for_immediate_pli_and_waits_for_idr() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(receiving.learn(
            12,
            &json!({"user_id": "7", "audio_ssrc": 100, "video_ssrc": 101,
                    "streams": [{"type": "video", "rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true, "quality": 100}]})
        ));
        receiving.want(HashMap::from([(7, (100, 1280 * 720))]));
        let _ = receiving.plan_ask();
        let entry = receiving.incoming.get_mut(&101).unwrap();
        let mut assembler = Assembler::new(Codec::H264);
        let idr = rtp::Packet {
            payload_type: Codec::H264.payload_types().0,
            marker: true,
            sequence: 1,
            timestamp: 90,
            ssrc: 101,
            payload: &[0x65, 1],
        };
        assert!(assembler.push(&idr).frame.is_some());
        assert!(!assembler.is_waiting());
        entry.assembler = Some(assembler);
        entry.needs_pli = false;

        receiving.active.insert(7, 101);
        receiving.request_keyframe(7, 101, KeyframeRequest::Soft);
        let entry = &receiving.incoming[&101];
        assert!(entry.soft_pli);
        assert!(!entry.needs_pli);
        assert!(!entry.assembler.as_ref().unwrap().is_waiting());

        receiving.request_keyframe(7, 102, KeyframeRequest::Hard);
        assert!(!receiving.incoming[&101].needs_pli);

        receiving.request_keyframe(7, 101, KeyframeRequest::Hard);
        let entry = &receiving.incoming[&101];
        assert!(entry.needs_pli);
        assert!(entry.assembler.as_ref().unwrap().is_waiting());

        // Inactive simulcast layer stays registered when video_ssrc != 0, and
        // DAVE transition keyframe refresh marks every subscribed SSRC.
        assert!(receiving.learn(
            12,
            &json!({"user_id": "8", "audio_ssrc": 200, "video_ssrc": 201,
                    "streams": [{"type": "video", "rid": "100", "ssrc": 201, "rtx_ssrc": 202, "active": false, "quality": 100}]})
        ));
        assert!(receiving.incoming.contains_key(&201));
        receiving.want(HashMap::from([
            (7, (100, 1280 * 720)),
            (8, (100, 1280 * 720)),
        ]));
        let _ = receiving.plan_ask();
        receiving.incoming.get_mut(&101).unwrap().needs_pli = false;
        receiving.incoming.get_mut(&201).unwrap().needs_pli = false;
        receiving.request_all_keyframes();
        assert!(receiving.incoming[&101].needs_pli);
        assert!(receiving.incoming[&201].needs_pli);

        // video_ssrc == 0 with only inactive streams still clears the camera.
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "8", "audio_ssrc": 200, "video_ssrc": 0,
                    "streams": [{"type": "video", "rid": "100", "ssrc": 201, "rtx_ssrc": 202, "active": false, "quality": 100}]})
        ));
        assert!(!receiving.incoming.contains_key(&201));
        let wake = receiving.plan_ask();
        assert_eq!(wake["201"], json!(100));
        assert_eq!(wake["pixelCounts"]["201"], json!(1280 * 720));

        // Explicit empty streams list drops the dormant SSRC.
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "8", "audio_ssrc": 200, "video_ssrc": 0, "streams": []})
        ));
        assert!(receiving.plan_ask().get("201").is_none());
    }

    #[test]
    fn camera_ignores_audio_only_op12_probe_rtx_unknown_pt_and_adopts_unannounced_ssrc() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(receiving.learn(
            12,
            &json!({"user_id": "7", "video_ssrc": 101,
                    "streams": [{"rid": "100", "ssrc": 101, "rtx_ssrc": 102, "active": true, "quality": 100}]})
        ));
        // Audio-only op 12 without video fields keeps the active camera intact.
        assert!(!receiving.learn(12, &json!({"user_id": "7", "audio_ssrc": 100})));
        assert!(receiving.incoming.contains_key(&101));

        receiving.want(HashMap::from([(7, (100, 1280 * 720))]));
        let _ = receiving.plan_ask();
        let now = Instant::now();
        let mk = |ssrc, pt, payload: &'static [u8]| rtp::Packet {
            payload_type: pt,
            marker: true,
            sequence: 1,
            ssrc,
            timestamp: 90,
            payload,
        };
        // Probe PT 96, RTX PT on media SSRC, and unknown PT 109 (e.g. VP9) must not touch last_received.
        assert!(!receiving.receive(&mk(101, 96, &[1, 2]), Some(Codec::H264), now));
        assert!(receiving.receive(&mk(101, rtp::H264_RTX, &[0, 1, 2]), Some(Codec::H264), now));
        assert!(receiving.receive(&mk(101, 109, &[1, 2, 3]), Some(Codec::H264), now));
        assert!(receiving.incoming[&101].last_received.is_none());
        assert!(receiving.incoming[&101].assembler.is_none());

        // Single wanted user without an op 12 SSRC adopts a valid-codec video packet.
        receiving.want(HashMap::from([
            (7, (100, 1280 * 720)),
            (9, (100, 1280 * 720)),
        ]));
        assert!(receiving.receive(&mk(555, rtp::H265, &[0x26, 0x01, 0xaf]), None, now));
        assert_eq!(receiving.incoming[&555].user, 9);
        assert_eq!(receiving.incoming[&555].rtx, Some(556));
    }

    #[test]
    fn wakes_multiple_dormant_cameras_by_ssrc_and_avoids_silent_unsub_loop() {
        let mut receiving = Receiving::new(VideoSink::default());
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "10", "video_ssrc": 0, "streams": [
                {"type": "video", "ssrc": 401, "rtx_ssrc": 402, "active": false, "quality": 100}
            ]})
        ));
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "11", "video_ssrc": 0, "streams": [
                {"type": "video", "ssrc": 501, "rtx_ssrc": 502, "active": false, "quality": 100}
            ]})
        ));
        receiving.want(HashMap::from([
            (10, (100, 640 * 360)),
            (11, (100, 640 * 360)),
        ]));
        let wake = receiving.plan_ask();
        assert_eq!(wake["401"], json!(100));
        assert_eq!(wake["501"], json!(100));

        let now = Instant::now();
        let pkt = |ssrc| rtp::Packet {
            payload_type: rtp::H264,
            marker: true,
            sequence: 1,
            timestamp: 90,
            ssrc,
            payload: &[0x65, 1],
        };
        assert!(receiving.receive(&pkt(401), None, now));
        assert!(receiving.receive(&pkt(501), None, now));
        assert_eq!(receiving.incoming[&401].user, 10);
        assert_eq!(receiving.incoming[&401].rtx, Some(402));
        assert_eq!(receiving.incoming[&501].user, 11);
        assert_eq!(receiving.incoming[&501].rtx, Some(502));

        // Silent camera that has already emitted must never trigger destructive unsub/resub.
        assert_eq!(
            camera_reassert_policy(true, true, Duration::from_secs(3), 0),
            (false, false)
        );
        assert_eq!(
            camera_reassert_policy(true, true, Duration::from_secs(6), 0),
            (true, false)
        );
        assert_eq!(
            camera_reassert_policy(true, true, Duration::from_secs(15), 1),
            (true, false)
        );
        // Startup black screen escalates to unsub/resub on cycle 2 and 4, then stops unsubbing.
        assert_eq!(
            camera_reassert_policy(false, true, Duration::from_secs(3), 0),
            (true, false)
        );
        assert_eq!(
            camera_reassert_policy(false, true, Duration::from_secs(3), 1),
            (true, true)
        );
        assert_eq!(
            camera_reassert_policy(false, true, Duration::from_secs(6), 5),
            (true, false)
        );
    }

    #[test]
    fn camera_ssrc_ownership_change_resets_incompatible_state_without_disturbing_unchanged_owners()
    {
        let mut receiving = Receiving::new(VideoSink::default());
        let now = Instant::now();

        // Owner A (user 10) starts filming on SSRC 700, while Owner C (user 30) films on 800.
        assert!(receiving.learn(
            12,
            &json!({"user_id": "10", "video_ssrc": 700, "streams": [
                {"type": "video", "ssrc": 700, "rtx_ssrc": 701, "active": true, "quality": 100}
            ]})
        ));
        assert!(receiving.learn(
            12,
            &json!({"user_id": "30", "video_ssrc": 800, "streams": [
                {"type": "video", "ssrc": 800, "rtx_ssrc": 801, "active": true, "quality": 100}
            ]})
        ));
        receiving.want(HashMap::from([
            (10, (100, 1280 * 720)),
            (20, (100, 1280 * 720)),
            (30, (100, 1280 * 720)),
        ]));
        let _ = receiving.plan_ask();

        let mk = |ssrc, seq, marker, payload: &'static [u8]| rtp::Packet {
            payload_type: rtp::H264,
            marker,
            sequence: seq,
            timestamp: u32::from(seq) * 90,
            ssrc,
            payload,
        };
        // Feed packets to A (partial fragment + active mapping) and C (simultaneous camera).
        assert!(receiving.receive(&mk(700, 1, true, &[0x65, 1]), None, now));
        assert!(receiving.receive(&mk(700, 2, false, &[0x7c, 0x81, 0xaa]), None, now));
        assert!(receiving.receive(&mk(800, 1, true, &[0x65, 2]), None, now));
        assert_eq!(receiving.active.get(&10), Some(&700));
        assert_eq!(receiving.incoming[&700].packets_seen, 2);
        assert!(receiving.incoming[&700].assembler.is_some());

        // Duplicate op 12 update for unchanged owner C must preserve C's state.
        assert!(!receiving.learn(
            12,
            &json!({"user_id": "30", "video_ssrc": 800, "streams": [
                {"type": "video", "ssrc": 800, "rtx_ssrc": 801, "active": true, "quality": 100}
            ]})
        ));
        assert_eq!(receiving.incoming[&800].packets_seen, 1);
        assert!(receiving.incoming[&800].assembler.is_some());

        // Owner B (user 20) receives the SAME SSRC 700 before A's leave op 12 even arrives!
        assert!(receiving.learn(
            12,
            &json!({"user_id": "20", "video_ssrc": 700, "streams": [
                {"type": "video", "ssrc": 700, "rtx_ssrc": 702, "active": true, "quality": 100}
            ]})
        ));
        assert_eq!(receiving.incoming[&700].user, 20);
        assert_eq!(receiving.incoming[&700].rtx, Some(702));
        assert_eq!(receiving.incoming[&700].packets_seen, 0);
        assert!(receiving.incoming[&700].assembler.is_none());
        assert!(receiving.incoming[&700].needs_pli);
        assert_eq!(
            receiving.active.get(&10),
            None,
            "old owner A active cleared"
        );
        // Simultaneous camera C remains completely unaffected.
        assert_eq!(receiving.incoming[&800].user, 30);
        assert_eq!(receiving.incoming[&800].packets_seen, 1);

        // Delayed tail fragment from A (seq 3, end of FU-A) cannot complete A's frame for B.
        assert!(receiving.receive(&mk(700, 3, true, &[0x7c, 0x41, 0xbb]), None, now));
        assert_eq!(receiving.active.get(&20), Some(&700));
        assert!(
            receiving.incoming[&700]
                .assembler
                .as_ref()
                .is_some_and(|a| a.is_waiting()),
            "B must stay waiting for its own keyframe"
        );

        // Owner A reconnects with a brand new SSRC 900 -> A and B both coexist cleanly.
        assert!(receiving.learn(
            12,
            &json!({"user_id": "10", "video_ssrc": 900, "streams": [
                {"type": "video", "ssrc": 900, "rtx_ssrc": 901, "active": true, "quality": 100}
            ]})
        ));
        assert_eq!(receiving.incoming[&900].user, 10);
        assert_eq!(receiving.incoming[&700].user, 20);
        assert_eq!(receiving.incoming[&800].user, 30);
    }
}
