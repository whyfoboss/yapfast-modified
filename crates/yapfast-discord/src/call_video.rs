//! A call's camera video: this account's camera out, announced with op 12,
//! and everyone else's in, as op 15 asks for it. Sending and receiving work
//! as a Go Live stream's do (`stream_connection.rs`): the same packetizing,
//! resending on NACK, reassembly and keyframe requests, and DAVE.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as channel,
    },
    time::Duration,
};

use anyhow::Result;
use serde_json::{Map, Value, json};
use tokio::{sync::mpsc, time::Instant};

use crate::{
    rtp::{self, Assembler, Codec, Packetizer},
    stream_connection::{Frame, SEND_CODEC, video_attributes},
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
const ACTIVE_SWITCH_QUIET: Duration = Duration::from_millis(150);
/// Downlink bandwidth estimate sent in RTCP REMB for active cameras.
const REMB_BITRATE: u64 = 15_000_000;

/// The camera's frames on their way to the call, and what the call asks of
/// the encoder.
pub struct Camera {
    pub(crate) frames: mpsc::Receiver<Frame>,
    pub(crate) keyframe: Arc<AtomicBool>,
    pub(crate) size: (u32, u32),
    pub(crate) fps: u32,
}

/// Where the encoder sends the camera's frames.
pub struct CameraSender {
    frames: mpsc::Sender<Frame>,
    keyframe: Arc<AtomicBool>,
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
}

/// A camera's frames from the encoder to the call: `width` by `height` at
/// `fps`, in [`SEND_CODEC`].
pub fn camera(width: u32, height: u32, fps: u32) -> (CameraSender, Camera) {
    // Enough slack to absorb keyframe bursts without dropping frames.
    let (frames, receiver) = mpsc::channel(12);
    let keyframe = Arc::new(AtomicBool::new(true));
    (
        CameraSender {
            frames,
            keyframe: keyframe.clone(),
        },
        Camera {
            frames: receiver,
            keyframe,
            size: (width, height),
            fps,
        },
    )
}

/// Someone else's camera, whole frames as they sent them.
pub struct VideoFrame {
    pub user: u64,
    pub codec: Codec,
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// This account's camera, sending.
pub(crate) struct Sending {
    camera: Camera,
    packetizer: Packetizer,
    history: rtp::History,
    packets: u32,
    octets: u32,
    reported: Instant,
}

impl Sending {
    pub fn new(camera: Camera, connection: &Connection) -> Self {
        Self {
            camera,
            packetizer: Packetizer::new(connection.video, SEND_CODEC),
            history: rtp::History::default(),
            packets: 0,
            octets: 0,
            reported: Instant::now() - SENDER_REPORTS,
        }
    }

    /// Announces the camera with op 12, as on a new connection.
    pub async fn announce(&mut self, connection: &mut Connection) -> Result<()> {
        self.packetizer = Packetizer::new(connection.video, SEND_CODEC);
        self.camera.keyframe.store(true, Ordering::Relaxed);
        let (ssrc, video, rtx) = (connection.ssrc, connection.video, connection.rtx);
        send_json(
            &mut connection.ws,
            12,
            video_attributes(ssrc, video, rtx, self.camera.size, self.camera.fps),
        )
        .await
    }

    /// The camera's next frame, waiting for it.
    pub async fn next(&mut self) -> Option<Frame> {
        self.camera.frames.recv().await
    }

    pub async fn send(&mut self, connection: &mut Connection, frame: Frame) -> Result<()> {
        let Some(payload) = connection.dave.encrypt(SEND_CODEC, &frame.data) else {
            return Ok(());
        };
        for mut packet in self
            .packetizer
            .packets(&payload, frame.timestamp, frame.keyframe)
        {
            self.history.remember(&packet);
            let clear = rtp::rtp_clear_len(&packet).unwrap_or(packet.len());
            self.packets = self.packets.wrapping_add(1);
            self.octets = self.octets.wrapping_add((packet.len() - clear) as u32);
            connection.transport.seal(&mut packet, clear)?;
            connection.udp.send(&packet).await?;
        }
        if self.reported.elapsed() >= SENDER_REPORTS {
            self.reported = Instant::now();
            let mut report = rtp::sender_report(
                connection.video,
                std::time::SystemTime::now(),
                frame.timestamp,
                self.packets,
                self.octets,
            );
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
        }
        Ok(())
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
    reorder: rtp::Reorder,
    assembler: Option<Assembler>,
    asked_quality: u8,
    needs_pli: bool,
    fir_seq: u8,
    asked: Instant,
    last_received: Option<Instant>,
    reported: (u32, u32),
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
    frames: channel::SyncSender<VideoFrame>,
}

impl Receiving {
    pub fn new(frames: channel::SyncSender<VideoFrame>) -> Self {
        Self {
            incoming: HashMap::new(),
            active: HashMap::new(),
            wants: HashMap::new(),
            frames,
        }
    }

    /// A new connection: SSRCs start over, and are announced again.
    pub fn reset(&mut self) {
        self.incoming.clear();
        self.active.clear();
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
        if let Some(streams) = data["streams"].as_array() {
            for stream in streams {
                let Some(media) = ssrc(&stream["ssrc"]) else {
                    continue;
                };
                let Some(kind) = stream["type"].as_str() else {
                    continue;
                };
                if !matches!(kind, "video" | "screen") || stream["active"] == false {
                    continue;
                }
                let quality = stream["quality"].as_u64().unwrap_or(0);
                let active_flag = stream["active"] == true;
                // RTX follows the video SSRC when the stream doesn't say.
                let rtx = ssrc(&stream["rtx_ssrc"])
                    .or_else(|| (Some(media) == top_video).then_some(top_rtx).flatten())
                    .unwrap_or_else(|| media.wrapping_add(1));
                layers.push((media, Some(rtx), quality, active_flag));
            }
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
        let new_set: HashMap<u32, (Option<u32>, bool)> = layers
            .into_iter()
            .map(|(media, rtx, _, _)| (media, (rtx, Some(media) == primary_ssrc)))
            .collect();
        let unchanged = self
            .incoming
            .iter()
            .filter(|(_, incoming)| incoming.user == user)
            .count()
            == new_set.len()
            && new_set.iter().all(|(&media, &(rtx, primary))| {
                self.incoming.get(&media).is_some_and(|incoming| {
                    incoming.user == user && incoming.rtx == rtx && incoming.primary == primary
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
        for (media, (rtx, primary)) in new_set {
            if let Some(existing) = self.incoming.get_mut(&media) {
                existing.rtx = rtx;
                existing.primary = primary;
            } else {
                self.incoming.insert(
                    media,
                    Incoming {
                        user,
                        rtx,
                        primary,
                        reorder: rtp::Reorder::default(),
                        assembler: None,
                        asked_quality: 0,
                        needs_pli: false,
                        fir_seq: 1,
                        asked: past_asked,
                        last_received: None,
                        reported: (0, 0),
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

    /// Requests an immediate keyframe (PLI+FIR) for `user`'s active camera SSRC
    /// after a decoder error or corrupt frame.
    pub fn request_keyframe(&mut self, user: u64) {
        let target_ssrc = self.active.get(&user).copied().or_else(|| {
            self.incoming
                .iter()
                .find(|(_, inc)| inc.user == user && inc.primary)
                .map(|(&ssrc, _)| ssrc)
        });
        if let Some(ssrc) = target_ssrc
            && let Some(incoming) = self.incoming.get_mut(&ssrc)
        {
            if let Some(assembler) = incoming.assembler.as_mut() {
                assembler.wait_for_keyframe();
            }
            incoming.needs_pli = true;
        }
    }

    /// Updates per-SSRC subscription state and builds the op 15 payload.
    pub fn plan_ask(&mut self) -> Value {
        let mut asked = Map::new();
        let mut pixels = Map::new();
        asked.insert("any".into(), json!(100));
        for (&ssrc, incoming) in &mut self.incoming {
            let (quality, shown) = self.wants.get(&incoming.user).copied().unwrap_or((0, 0));
            if quality == 0 {
                asked.insert(ssrc.to_string(), json!(0));
                incoming.asked_quality = 0;
                incoming.needs_pli = false;
                incoming.assembler = None;
                incoming.reorder.clear();
                incoming.reported = (0, 0);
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
                    incoming.reported = (0, 0);
                    incoming.needs_pli = true;
                    incoming.asked = Instant::now() - KEYFRAME_REQUESTS;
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
    pub async fn receive(
        &mut self,
        connection: &mut Connection,
        packet: &rtp::Packet<'_>,
    ) -> Result<bool> {
        let held = if let Some((&video, _)) = self
            .incoming
            .iter()
            .find(|(_, incoming)| incoming.rtx == Some(packet.ssrc))
        {
            match rtp::Held::unwrap_rtx(packet, video) {
                Some(held) => held,
                None => return Ok(true),
            }
        } else if self.incoming.contains_key(&packet.ssrc) {
            rtp::Held::new(packet)
        } else {
            return Ok(false);
        };
        let Some(user) = self.incoming.get(&held.ssrc).map(|inc| inc.user) else {
            return Ok(true);
        };
        let now = Instant::now();
        if let Some(&current) = self.active.get(&user)
            && current != held.ssrc
        {
            let target_primary = self.incoming.get(&held.ssrc).is_some_and(|inc| inc.primary);
            let current_active = self.incoming.get(&current).is_some_and(|inc| {
                inc.primary
                    && !target_primary
                    && inc
                        .last_received
                        .is_some_and(|at| now.saturating_duration_since(at) < ACTIVE_SWITCH_QUIET)
            });
            if current_active {
                return Ok(true);
            }
            self.active.insert(user, held.ssrc);
            if let Some(incoming) = self.incoming.get_mut(&held.ssrc) {
                incoming.assembler = None;
                incoming.reorder.clear();
                incoming.reported = (0, 0);
                incoming.needs_pli = true;
            }
        } else {
            self.active.entry(user).or_insert(held.ssrc);
        }
        let Some(incoming) = self.incoming.get_mut(&held.ssrc) else {
            return Ok(true);
        };
        incoming.last_received = Some(now);
        let Some(codec) = Codec::from_payload_type(held.packet().payload_type)
            .or(connection.codec)
            .or_else(|| incoming.assembler.as_ref().map(Assembler::codec))
        else {
            return Ok(true);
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
        incoming.reorder.insert(held, std::time::Instant::now());
        if incoming.reorder.resyncs() != resyncs_before {
            if let Some(assembler) = incoming.assembler.as_mut() {
                assembler.wait_for_keyframe();
            }
            incoming.needs_pli = true;
        }
        Ok(true)
    }

    /// Puts frames together from what arrived, hands them on, asks again for
    /// what's missing, and sends receiver reports / REMB for active cameras.
    pub async fn repair(&mut self, connection: &mut Connection) -> Result<()> {
        let now = std::time::Instant::now();
        let async_now = Instant::now();
        for (&ssrc, incoming) in &mut self.incoming {
            let wanted = incoming.asked_quality > 0
                || self.wants.get(&incoming.user).is_some_and(|(q, _)| *q > 0);
            let mut send_pli = incoming.needs_pli;
            if let Some(assembler) = incoming.assembler.as_mut() {
                let codec = assembler.codec();
                let mut lost = false;
                let (ready, _) = incoming.reorder.ready_for_playback(now);
                for held in ready {
                    let pushed = assembler.push(&held.packet());
                    lost |= pushed.lost;
                    let Some(frame) = pushed.frame else { continue };
                    let Some(data) = connection.dave.decrypt(incoming.user, frame.data) else {
                        assembler.wait_for_keyframe();
                        lost = true;
                        continue;
                    };
                    let frame = VideoFrame {
                        user: incoming.user,
                        codec,
                        data,
                        keyframe: frame.keyframe,
                    };
                    if let Err(channel::TrySendError::Full(_)) = self.frames.try_send(frame) {
                        // Decoding is behind; what follows needs this frame.
                        assembler.wait_for_keyframe();
                        lost = true;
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
            if send_pli && wanted && incoming.asked.elapsed() >= KEYFRAME_REQUESTS {
                incoming.asked = async_now;
                incoming.needs_pli = false;
                let mut request = rtp::picture_loss(connection.ssrc, ssrc);
                request.extend_from_slice(&rtp::full_intra_request(
                    connection.ssrc,
                    ssrc,
                    incoming.fir_seq,
                ));
                incoming.fir_seq = incoming.fir_seq.wrapping_add(1);
                connection.transport.seal(&mut request, rtp::RTCP_CLEAR)?;
                connection.udp.send(&request).await?;
            } else if !wanted {
                incoming.needs_pli = false;
            }
            if incoming.asked_quality > 0
                && incoming.report_sent.elapsed() >= SENDER_REPORTS
                && let Some((highest, lost)) = incoming.reorder.counts()
            {
                incoming.report_sent = async_now;
                let (expected, missed) = (
                    highest.wrapping_sub(incoming.reported.0),
                    lost.saturating_sub(incoming.reported.1),
                );
                let fraction =
                    (u64::from(missed) * 256 / u64::from(expected.max(1))).min(255) as u8;
                incoming.reported = (highest, lost);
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_cameras_from_op_12_and_forgets_stopped_ones() {
        let (frames, _) = channel::sync_channel(1);
        let mut receiving = Receiving::new(frames);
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
        let (frames, _) = channel::sync_channel(1);
        let mut receiving = Receiving::new(frames);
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
        let (frames, _) = channel::sync_channel(1);
        let mut receiving = Receiving::new(frames);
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

        receiving.request_keyframe(7);
        let entry = &receiving.incoming[&101];
        assert!(entry.needs_pli);
        assert!(entry.assembler.as_ref().unwrap().is_waiting());
    }
}
