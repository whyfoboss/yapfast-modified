//! A call's camera video: this account's camera out, announced with op 12,
//! and everyone else's in, as op 15 asks for it. Sending and receiving work
//! as a Go Live stream's do (`stream_connection.rs`): the same packetizing,
//! resending on NACK, reassembly and keyframe requests, and DAVE.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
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
    voice_connection::{Connection, send_json},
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
const REMB_BITRATE: u64 = 15_000_000;
/// The camera's initial rate and cap, in bit/s.
const CAMERA_BITRATE: u32 = 2_500_000;
const ECHOED: usize = 4;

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
}

impl CameraSender {
    /// Queues a frame. A full queue drops it and asks for a keyframe.
    pub fn send(&self, frame: Frame) {
        if self.frames.try_send(frame).is_err() {
            self.keyframe.store(true, Ordering::Relaxed);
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
            if due > Instant::now() {
                tokio::time::sleep_until(due).await;
            }
            SendWork::Packets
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
        self.pending.extend(schedule(Instant::now(), packets, rate));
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
            connection.udp.send(&packet).await?;
            self.pacing.sent(std::time::Instant::now(), packet.len());
        }
        if self.pending.is_empty() && self.reported.elapsed() >= SENDER_REPORTS {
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
            connection.udp.send(&report).await?;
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
            connection.udp.send(&again).await?;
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
    /// Active SSRC currently supplying each filming user's video frames.
    active: HashMap<u64, u32>,
    /// The quality asked for each person's camera, 0 to 100, and the
    /// pixels it shows at.
    wants: HashMap<u64, (u8, u32)>,
    repair_window: Duration,
    last_upgrade_request: Instant,
    frames: VideoSink,
}

impl Receiving {
    pub fn new(frames: VideoSink) -> Self {
        Self {
            incoming: HashMap::new(),
            active: HashMap::new(),
            wants: HashMap::new(),
            repair_window: repair_window(DEFAULT_CAMERA_RTT),
            last_upgrade_request: Instant::now(),
            frames,
        }
    }

    /// A new connection: SSRCs start over, and are announced again.
    pub fn reset(&mut self) {
        self.incoming.clear();
        self.active.clear();
        self.repair_window = repair_window(DEFAULT_CAMERA_RTT);
        self.last_upgrade_request = Instant::now();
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
        else {
            return false;
        };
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
                let Some(kind) = stream["type"].as_str() else {
                    continue;
                };
                if !matches!(kind, "video" | "screen") {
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
        // but still treat `video_ssrc == 0` with only inactive layers as camera off.
        if top_video.is_some() || !layers.is_empty() {
            layers.extend(inactive_layers);
        }
        if layers.is_empty()
            && let Some(video) = top_video
        {
            let rtx = top_rtx.unwrap_or_else(|| video.wrapping_add(1));
            layers.push((video, Some(rtx), 100, true));
        }
        if layers.is_empty() {
            self.incoming.retain(|_, incoming| incoming.user != user);
            self.active.remove(&user);
            return false;
        }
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
            if let Some(existing) = self.incoming.get_mut(&media) {
                existing.rtx = rtx;
                existing.primary = primary;
                existing.quality = quality;
            } else {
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
                        needs_pli: false,
                        soft_pli: false,
                        fir_seq: 1,
                        asked: past_asked,
                        subscribed_at: None,
                        last_reassert: past_reassert,
                        last_received: None,
                        dave_drops: 0,
                        last_dave_log: None,
                        reported: None,
                        last_report: None,
                        report_sent: past_report,
                    },
                );
            }
        }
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
        for incoming in self.incoming.values_mut() {
            if incoming.asked_quality > 0 {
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
                incoming.needs_pli = false;
                incoming.soft_pli = false;
                incoming.assembler = None;
                incoming.reorder.clear();
                incoming.reported = None;
            } else {
                if incoming.primary {
                    asked.insert(ssrc.to_string(), json!(quality));
                    pixels.insert(ssrc.to_string(), json!(shown));
                }
                if incoming.asked_quality == 0 {
                    // Fresh subscription starts from a keyframe, without tearing
                    // down already-active subscriptions on unrelated layout/join updates.
                    incoming.assembler = None;
                    incoming.reorder.clear();
                    incoming.reported = None;
                    incoming.needs_pli = true;
                    incoming.asked = now - KEYFRAME_REQUESTS;
                    incoming.subscribed_at = Some(now);
                    incoming.last_reassert = now;
                } else if quality > incoming.asked_quality && incoming.primary {
                    incoming.needs_pli = true;
                }
                incoming.asked_quality = quality;
            }
        }
        asked.insert("pixelCounts".into(), Value::Object(pixels));
        Value::Object(asked)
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
        let (ssrc, candidate) = if let Some(candidate) = self.incoming.get(&packet.ssrc) {
            (packet.ssrc, candidate)
        } else if let Some((&media, candidate)) = self
            .incoming
            .iter()
            .find(|(_, incoming)| incoming.rtx == Some(packet.ssrc))
        {
            (media, candidate)
        } else {
            return false;
        };
        if candidate.asked_quality == 0 {
            return true;
        }
        let user = candidate.user;
        let current = self.active.get(&user).copied();
        let media_packet = packet.ssrc == ssrc && !packet.payload.is_empty();
        if current != Some(ssrc)
            && (!media_packet
                || current
                    .and_then(|previous| self.incoming.get(&previous))
                    .is_some_and(|inc| {
                        (inc.primary, inc.quality) >= (candidate.primary, candidate.quality)
                            && inc
                                .last_received
                                .is_some_and(|at| now.duration_since(at) < ACTIVE_SWITCH_QUIET)
                    }))
        {
            // RTX and padding can arrive after a layer switch.
            return true;
        }
        let held = if packet.ssrc == ssrc {
            rtp::Held::new(packet)
        } else if let Some(held) = rtp::Held::unwrap_rtx(packet, ssrc) {
            held
        } else {
            return true;
        };
        let Some(codec) = Codec::from_payload_type(held.payload_type)
            .or(fallback_codec)
            .or_else(|| candidate.assembler.as_ref().map(Assembler::codec))
        else {
            return true;
        };
        if current != Some(ssrc) {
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
        let resyncs_before = incoming.reorder.resyncs();
        let arrival = incoming.reorder.insert(held, now.into_std());
        if media_packet && arrival == rtp::Arrival::New {
            incoming.last_received = Some(now);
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
        // Track which filming users are actively receiving packets on any simulcast layer.
        let mut user_last_received: HashMap<u64, Instant> = HashMap::new();
        for incoming in self.incoming.values() {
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
        }
        for (&ssrc, incoming) in &mut self.incoming {
            let wanted = incoming.asked_quality > 0
                || self.wants.get(&incoming.user).is_some_and(|(q, _)| *q > 0);
            let mut send_pli = incoming.needs_pli;
            if let Some(assembler) = incoming.assembler.as_mut() {
                let codec = assembler.codec();
                let mut lost = false;
                let (ready, _) = incoming
                    .reorder
                    .ready_for_playback_with(now, self.repair_window);
                for held in ready {
                    let awaiting_keyframe = assembler.is_waiting();
                    let pushed = assembler.push_for_decryption(&held.packet(), false);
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
                        assembler.wait_for_keyframe();
                        lost = true;
                        continue;
                    };
                    incoming.dave_drops = 0;
                    let keyframe =
                        frame.keyframe || codec == Codec::Av1 && rtp::av1_recovery_keyframe(&data);
                    if codec == Codec::Av1 && (awaiting_keyframe || pushed.lost) && !keyframe {
                        assembler.wait_for_keyframe();
                        lost = true;
                        continue;
                    }
                    if self.active.get(&incoming.user) == Some(&ssrc)
                        && let Some(sink) = self.frames.get()
                    {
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
                    connection.udp.send(&request).await?;
                }
                send_pli |= lost;
            }
            if wanted && incoming.asked_quality > 0 && incoming.primary {
                let silent_since = user_last_received
                    .get(&incoming.user)
                    .copied()
                    .or(incoming.subscribed_at);
                if silent_since
                    .is_some_and(|at| async_now.duration_since(at) >= SILENT_CAMERA_REASSERT)
                    && async_now.duration_since(incoming.last_reassert) >= SILENT_CAMERA_REASSERT
                {
                    incoming.last_reassert = async_now;
                    send_pli = true;
                    reassert_wants = true;
                    tracing::info!(
                        user = incoming.user,
                        ssrc,
                        asked_quality = incoming.asked_quality,
                        dave = connection.dave.status(),
                        "wanted remote camera is silent; reasserting op 15 and PLI"
                    );
                }
            }
            if (send_pli || incoming.soft_pli)
                && wanted
                && incoming.asked.elapsed() >= KEYFRAME_REQUESTS
            {
                incoming.asked = async_now;
                incoming.needs_pli = false;
                incoming.soft_pli = false;
                let mut request = rtp::picture_loss(connection.ssrc, ssrc);
                if send_pli {
                    request.extend_from_slice(&rtp::full_intra_request(
                        connection.ssrc,
                        ssrc,
                        incoming.fir_seq,
                    ));
                    incoming.fir_seq = incoming.fir_seq.wrapping_add(1);
                }
                connection.transport.seal(&mut request, rtp::RTCP_CLEAR)?;
                connection.udp.send(&request).await?;
            } else if !wanted {
                incoming.needs_pli = false;
                incoming.soft_pli = false;
            } else {
                incoming.needs_pli = send_pli;
            }
            if incoming.asked_quality > 0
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
                    && u64::from(incoming.asked_quality) > incoming.quality
                    && expected > 0
                    && self.active.get(&incoming.user) == Some(&ssrc)
                    && should_poll_upgrade(
                        async_now,
                        self.last_upgrade_request,
                        incoming.last_received,
                        fraction,
                    );
                let (middle, delay) = incoming.last_report.map_or((0, 0), |(middle, heard)| {
                    (middle, (heard.elapsed().as_secs_f64() * 65536.0) as u32)
                });
                let mut report = rtp::receiver_report(
                    connection.ssrc,
                    ssrc,
                    (highest, lost, fraction),
                    (middle, delay),
                );
                let remb = rtp::remb_packet(connection.ssrc, &[ssrc], REMB_BITRATE);
                report.extend_from_slice(&remb);
                connection.transport.seal(&mut report, rtp::RTCP_CLEAR)?;
                connection.udp.send(&report).await?;
            }
        }
        if request_upgrade || reassert_wants {
            if request_upgrade {
                self.last_upgrade_request = async_now;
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
    async fn sending_camera_waits_for_paced_packets_without_draining_frames() {
        use futures_util::FutureExt;

        let (sender, camera) = camera(1280, 720, 30);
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
        assert!(sending.next().now_or_never().is_none());
        sending.pending[0].0 = Instant::now();
        assert!(matches!(sending.next().await, SendWork::Packets));
        sending.pending.clear();
        assert!(matches!(sending.next().await, SendWork::Frame(frame) if frame.timestamp == 90));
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
        assert!(receiving.receive(&high, None, now + ACTIVE_SWITCH_QUIET));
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
    }
}
