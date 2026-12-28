//! A call's media connection: this account's microphone out as Opus, and
//! everyone else's in, decoded per speaker for Yapfast to mix; and cameras
//! both ways (`call_video.rs`). It runs on a thread of its own with a small
//! runtime, as a Go Live stream does, over the same voice connection
//! (`voice_connection.rs`).

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, MissedTickBehavior},
};

use crate::{
    call_stats::{CallStats, PING_EVERY, Reported},
    call_video::{self, Camera, KeyframeRequest, Receiving, SendWork, VideoSink},
    dave::Dave,
    opus, rtp,
    voice::{FRAME, Listener, MOVE_GRACE, Surplus},
    voice_connection::{
        Closed, Connection, Identity, is_transient_udp_error, lock, receive, recv_udp, send_json,
        send_udp,
    },
};

/// The microphone's bit rate and mode: stereo at 128 kbit/s in Opus's music
/// mode, as songbird sent it when it ran calls, and as Yapfast's voice
/// processing was tuned with.
const BITRATE: i32 = 128_000;
/// 20 ms of Opus silence, which Discord's clients send five of when they
/// stop talking.
const SILENCE: [u8; 3] = [0xf8, 0xff, 0xfe];
const SILENT_FRAMES: u8 = 5;
/// Op 5's flag for a microphone.
const MICROPHONE: u8 = 1;
/// How often UDP carries a keepalive, so a quiet connection stays open
/// through NAT, as songbird, which ran calls before, sent one.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// A speaker's audio starts playing once this many packets wait: 60 ms.
const START: usize = 3;
/// At most this many packets wait, 400 ms; beyond, the oldest go, so a
/// stall never turns into lasting delay.
const MOST: usize = 20;
/// A speaker missing this many packets in a row has stopped: 100 ms.
const GONE: u8 = 5;
/// A decoded frame quieter than this, in mean square of full scale, can be
/// skipped unheard: -50 dBFS. The end of a word, such as an "s" or a
/// vowel dying away, is often quieter than -40 dBFS, and skipping it cut
/// the word short.
const QUIET: f32 = 1e-5;
/// A frame skipped fades into the next over this many samples per channel,
/// 5 ms, so the skip doesn't click.
const SPLICE: usize = FRAME / 4;
/// At most this many datagrams waiting in the socket are read before a
/// tick plays.
const CATCH_UP: usize = 128;
const TWCC_INTERVAL: Duration = Duration::from_millis(100);
/// A speaker heard from no more in this long gives up their decoder.
const FORGET: Duration = Duration::from_secs(10);
/// A tick this late means the call stalled rather than woke late: its
/// schedule starts again from now instead of rushing out what it missed.
const STALLED: Duration = Duration::from_millis(100);
/// While a speaker's audio is dropped for one reason, it's logged again
/// after this many more packets: 10 s.
const STILL_DROPPING: u32 = 500;
/// The most SSRCs whose audio is dropped that a call keeps count of.
const MAX_DROPPED: usize = 64;
/// Gateway drops in a row that resuming or reconnecting may follow.
const RETRIES: u32 = 3;
/// How long a connection holds before its drop no longer counts with
/// those before.
const STEADY: Duration = Duration::from_secs(60);
/// How much longer each resume after the first waits.
const RESUME_WAIT: Duration = Duration::from_secs(1);

/// What the microphone sends: written by Yapfast, read every 20 ms.
pub(crate) struct Sending {
    pub buffer: Arc<Mutex<VecDeque<f32>>>,
    pub playing: Arc<AtomicBool>,
}

/// Orders for a running call.
pub(crate) enum Order {
    /// Connect to another voice server, as for another channel.
    Move(Identity, oneshot::Sender<Result<()>>),
    /// Send the camera's frames, or stop.
    Film(Option<Camera>),
    /// Ask for these people's cameras, at a quality from 0 to 100 and the
    /// pixels they show at; no others.
    Want(HashMap<u64, (u8, u32)>),
    RequestKeyframe(u64, u32, KeyframeRequest),
    Leave,
}

/// Starts a call on a thread of its own. The receiver says whether the
/// first connection succeeded.
pub(crate) fn start(
    identity: Identity,
    decode_codecs: Vec<rtp::Codec>,
    listener: Arc<dyn Listener>,
    sending: Arc<Mutex<Option<Sending>>>,
    video: VideoSink,
    stats: Arc<CallStats>,
) -> Result<(mpsc::UnboundedSender<Order>, oneshot::Receiver<Result<()>>)> {
    let (orders, ordered) = mpsc::unbounded_channel();
    let (ready, connected) = oneshot::channel();
    std::thread::Builder::new()
        .name("yapfast-discord-call".into())
        .spawn(move || {
            listener.on_call_thread();
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready.send(Err(error.into()));
                    return;
                }
            };
            runtime.block_on(run(
                identity,
                decode_codecs,
                listener,
                sending,
                video,
                stats,
                ordered,
                ready,
            ));
        })?;
    Ok((orders, connected))
}

/// Why the media loop stopped.
enum Ended {
    Left,
    Moved(Identity, oneshot::Sender<Result<()>>),
    Dropped(anyhow::Error),
}

/// Runs `future` while continuing to handle call orders so leaves and server
/// moves immediately interrupt a stuck reconnect or handshake.
async fn race_orders<T>(
    future: impl std::future::Future<Output = T>,
    media: &mut Media,
    video_ssrc: u32,
    orders: &mut mpsc::UnboundedReceiver<Order>,
) -> std::result::Result<T, Ended> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            order = orders.recv() => match order {
                None | Some(Order::Leave) => return Err(Ended::Left),
                Some(Order::Move(newer, reply)) => return Err(Ended::Moved(newer, reply)),
                Some(Order::Film(camera)) => {
                    media.filming = camera.map(|camera| call_video::Sending::new(camera, video_ssrc));
                }
                Some(Order::Want(wants)) => media.watching.want(wants),
                Some(Order::RequestKeyframe(user, ssrc, request)) => {
                    media.watching.request_keyframe(user, ssrc, request);
                }
            },
            result = &mut future => return Ok(result),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut identity: Identity,
    decode_codecs: Vec<rtp::Codec>,
    listener: Arc<dyn Listener>,
    sending: Arc<Mutex<Option<Sending>>>,
    video: VideoSink,
    stats: Arc<CallStats>,
    mut orders: mpsc::UnboundedReceiver<Order>,
    mut ready: oneshot::Sender<Result<()>>,
) {
    let offered = codecs_for(&decode_codecs);
    let opened = tokio::select! {
        _ = ready.closed() => None,
        opened = Connection::open(&identity, offered.clone(), &[]) => Some(opened),
    };
    let mut connection = match opened {
        None => return,
        Some(Ok(mut connection)) => {
            if ready.send(Ok(())).is_err() {
                let _ = connection.ws.close(None).await;
                return;
            }
            connection
        }
        Some(Err(error)) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let mut media = match Media::new(video, stats) {
        Ok(media) => media,
        Err(error) => {
            listener.disconnected(&format!("{error:#}"));
            return;
        }
    };
    let mut drops = 0;
    loop {
        let up = std::time::Instant::now();
        let mut ended = media
            .run(&mut connection, &listener, &sending, &mut orders)
            .await;
        // Disconnected from the call: kicked from voice, or moved to a
        // channel on another voice server, which Discord names just after.
        // The call waits a while for the move before it ends.
        if let Ended::Dropped(error) = &ended
            && matches!(closed(error), Some(4014 | 4022))
        {
            listener.disconnected(&format!("{error:#}"));
            ended = media.wait_for_move(&connection, &mut orders).await;
        }
        loop {
            match ended {
                Ended::Left => {
                    let _ = connection.ws.close(None).await;
                    return;
                }
                Ended::Moved(to, reply) => {
                    let _ = connection.ws.close(None).await;
                    let opening = async {
                        let open = || {
                            tokio::time::timeout(
                                super::voice_connection::HANDSHAKE,
                                Connection::open(&to, offered.clone(), &[]),
                            )
                        };
                        if let Ok(Ok(opened)) = open().await {
                            return Ok(opened);
                        }
                        open().await?
                    };
                    let opened =
                        match race_orders(opening, &mut media, connection.video, &mut orders).await
                        {
                            Ok(result) => result,
                            Err(Ended::Left) => return,
                            Err(newer) => {
                                ended = newer;
                                continue;
                            }
                        };
                    match opened {
                        Ok(moved) => {
                            connection = moved;
                            identity = to;
                            media.reset();
                            drops = 0;
                            let _ = reply.send(Ok(()));
                        }
                        Err(error) => {
                            let reason = format!("{error:#}");
                            let _ = reply.send(Err(error));
                            tracing::warn!(%reason, "voice move failed; waiting for a new assignment");
                            ended = media.wait_for_move(&connection, &mut orders).await;
                            continue;
                        }
                    }
                }
                Ended::Dropped(error) => {
                    // Drops count in a row: a connection that held a while starts
                    // the count again, so a long call survives the odd blip.
                    if up.elapsed() >= STEADY {
                        drops = 0;
                    }
                    drops += 1;
                    // The session ended: final.
                    if closed(&error) == Some(4006) || drops > RETRIES {
                        listener.disconnected(&format!("{error:#}"));
                        return;
                    }
                    tracing::info!(
                        error = format!("{error:#}"),
                        "the call's voice connection dropped"
                    );
                    // The first try goes at once, so a blip passes unheard; the
                    // rest wait longer each time, rather than hammering a voice
                    // server that's struggling. Keep listening for Leave/Move so a
                    // voice server migration never stalls behind a dead-server retry.
                    let video_ssrc = connection.video;
                    let wait = RESUME_WAIT * (drops - 1);
                    let recovered = {
                        let reconnect = async {
                            tokio::time::sleep(wait).await;
                            match connection.resume(&identity).await {
                                Ok(()) => Ok(None),
                                Err(resume) => {
                                    tracing::info!(
                                        error = format!("{resume:#}"),
                                        "couldn't resume the call; connecting again"
                                    );
                                    Connection::open(&identity, offered.clone(), &[])
                                        .await
                                        .map(Some)
                                }
                            }
                        };
                        race_orders(reconnect, &mut media, video_ssrc, &mut orders).await
                    };
                    match recovered {
                        Ok(Ok(None)) => media.watching.on_resumed(),
                        Ok(Ok(Some(again))) => {
                            connection = again;
                            media.reset();
                        }
                        Ok(Err(again)) => {
                            listener.disconnected(&format!("{error:#}; then {again:#}"));
                            return;
                        }
                        Err(newer) => {
                            ended = newer;
                            continue;
                        }
                    }
                }
            }
            break;
        }
    }
}

/// The voice gateway's close code, when it closed with one.
fn closed(error: &anyhow::Error) -> Option<u16> {
    error
        .downcast_ref::<Closed>()
        .and_then(|closed| closed.code)
}

/// What a call offers: Opus, H264 for the camera both ways, and VP8, AV1,
/// plus optional H265 (when built with an HEVC decoder) to receive.
fn codecs_for(decode_codecs: &[rtp::Codec]) -> Value {
    let mut list = vec![
        json!({"name": "opus", "type": "audio", "priority": 1000, "payload_type": rtp::OPUS}),
        json!({"name": "H264", "type": "video", "priority": 1000, "payload_type": rtp::H264,
               "rtx_payload_type": rtp::H264_RTX, "encode": true, "decode": true}),
        json!({"name": "VP8", "type": "video", "priority": 2000, "payload_type": rtp::VP8,
               "rtx_payload_type": rtp::VP8_RTX, "encode": false, "decode": true}),
        json!({"name": "AV1", "type": "video", "priority": 3000, "payload_type": rtp::AV1,
               "rtx_payload_type": rtp::AV1_RTX, "encode": false, "decode": true}),
    ];
    if decode_codecs.contains(&rtp::Codec::H265) {
        list.push(json!({
            "name": "H265", "type": "video", "priority": 4000, "payload_type": rtp::H265,
            "rtx_payload_type": rtp::H265_RTX, "encode": false, "decode": true
        }));
    }
    Value::Array(list)
}

#[cfg(test)]
fn codecs() -> Value {
    codecs_for(&[rtp::Codec::H264, rtp::Codec::Vp8, rtp::Codec::Av1])
}

/// The call's audio and video, kept across moves and reconnections.
struct Media {
    encoder: opus::Encoder,
    /// One frame of the microphone, in both channels, and its Opus packet.
    pcm: Vec<f32>,
    packet: Vec<u8>,
    sequence: u16,
    /// Goes on 20 ms every tick, sending or not, as a microphone's clock
    /// does. WebRTC's jitter buffer, which plays this account in Discord's
    /// clients, takes a pause the timestamps don't show for packets arriving
    /// that much late, raises its delay to match, and holds back the start of
    /// what comes after the pause.
    timestamp: u32,
    /// Whether op 5 says this account is speaking, and the silent frames
    /// still to send since it stopped.
    speaking: bool,
    silent: u8,
    /// Everyone else, by their audio SSRC, and whose each SSRC is.
    speakers: HashMap<u32, Speaker>,
    users: HashMap<u32, u64>,
    /// Why each SSRC's audio is being dropped and how many packets have
    /// gone, and whether the microphone was last sent end-to-end encrypted,
    /// as logged.
    dropped: HashMap<u32, (String, u32)>,
    encrypting: Option<bool>,
    /// This account's camera, while it films, and everyone else's.
    filming: Option<call_video::Sending>,
    watching: Receiving,
    /// How the connection is doing, for Yapfast to show, and what Discord's
    /// last receiver reports said about this account's packets.
    stats: Arc<CallStats>,
    reported: Reported,
    twcc: rtp::TwccFeedback,
    twcc_media: u32,
    outbound_media_confirmed: bool,
    inbound_media_confirmed: bool,
}

/// One tick, even when VAD supplies no microphone samples. Release the mic
/// locks before calling the per-call effect mixer.
fn prepare_outgoing(
    pcm: &mut [f32],
    sending: &Mutex<Option<Sending>>,
    listener: &dyn Listener,
) -> bool {
    let playing = {
        let sending = lock(sending);
        match sending.as_ref() {
            Some(sending) if sending.playing.load(Ordering::Relaxed) => {
                let mut buffer = lock(&sending.buffer);
                let count = buffer.len().min(FRAME);
                for (out, sample) in pcm.chunks_exact_mut(2).zip(buffer.drain(..count)) {
                    out.fill(sample);
                }
                pcm[count * 2..].fill(0.0);
                true
            }
            _ => false,
        }
    };
    if !playing {
        pcm.fill(0.0);
    }
    listener.outgoing(pcm, playing)
}

impl Media {
    fn new(video: VideoSink, stats: Arc<CallStats>) -> Result<Self> {
        Ok(Self {
            encoder: opus::Encoder::new(2, opus::Application::Audio, BITRATE)?,
            pcm: vec![0.0; FRAME * 2],
            packet: vec![0; 1500],
            sequence: rand::random(),
            timestamp: rand::random(),
            speaking: false,
            silent: 0,
            speakers: HashMap::new(),
            users: HashMap::new(),
            dropped: HashMap::new(),
            encrypting: None,
            filming: None,
            watching: Receiving::new(video),
            stats,
            reported: Reported::default(),
            twcc: rtp::TwccFeedback::new(std::time::Instant::now()),
            twcc_media: 0,
            outbound_media_confirmed: false,
            inbound_media_confirmed: false,
        })
    }

    /// A new connection: speakers, cameras and their SSRCs start over.
    fn reset(&mut self) {
        self.speakers.clear();
        self.users.clear();
        self.dropped.clear();
        self.encrypting = None;
        self.speaking = false;
        self.silent = 0;
        self.watching.reset();
        self.reported.reset();
        self.twcc = rtp::TwccFeedback::new(std::time::Instant::now());
        self.twcc_media = 0;
    }

    async fn run(
        &mut self,
        connection: &mut Connection,
        listener: &Arc<dyn Listener>,
        sending: &Mutex<Option<Sending>>,
        orders: &mut mpsc::UnboundedReceiver<Order>,
    ) -> Ended {
        for (op, data) in std::mem::take(&mut connection.early) {
            self.learn(op, &data);
            self.watching.learn(op, &data);
        }
        // Each heartbeat measures the ping, which Discord's web client
        // measures this often.
        let interval = connection.interval.min(PING_EVERY);
        let mut heartbeat = tokio::time::interval_at(Instant::now() + interval, interval);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut ticks = tokio::time::interval(Duration::from_millis(20));
        // Windows wakes timers on its 15.6 ms clock, so a 20 ms tick often
        // comes at 31 ms. Catching up on the ticks missed keeps 50 frames a
        // second each way; delaying them sent and played two thirds of that.
        ticks.set_missed_tick_behavior(MissedTickBehavior::Burst);
        let mut keepalive = tokio::time::interval(KEEPALIVE);
        let mut twcc_tick = tokio::time::interval(TWCC_INTERVAL);
        twcc_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut datagram = vec![0u8; 4096];
        let result: Result<Ended> = async {
            // A new connection hears about the camera again, and what's
            // wanted of others'.
            if let Some(filming) = self.filming.as_mut() {
                filming.announce(connection).await?;
            }
            self.watching.ask(connection).await?;
            loop {
                let ack_deadline = connection.ack_deadline();
                tokio::select! {
                    _ = tokio::time::sleep_until(ack_deadline.unwrap_or_else(Instant::now)), if ack_deadline.is_some() => {
                        connection.check_heartbeat_ack()?;
                    }
                    order = orders.recv() => match order {
                        None | Some(Order::Leave) => return Ok(Ended::Left),
                        Some(Order::Move(to, reply)) => return Ok(Ended::Moved(to, reply)),
                        Some(Order::Film(Some(camera))) => {
                            let mut filming = call_video::Sending::new(camera, connection.video);
                            filming.announce(connection).await?;
                            self.filming = Some(filming);
                        }
                        Some(Order::Film(None)) => {
                            if self.filming.take().is_some() {
                                call_video::Sending::clear(connection).await?;
                            }
                        }
                        Some(Order::Want(wants)) => {
                            self.watching.want(wants);
                            self.watching.ask(connection).await?;
                        }
                        Some(Order::RequestKeyframe(user, ssrc, request)) => {
                            self.watching.request_keyframe(user, ssrc, request);
                            self.watching.repair(connection).await?;
                        }
                    },
                    work = async {
                        match self.filming.as_mut() {
                            Some(filming) => filming.next().await,
                            None => std::future::pending().await,
                        }
                    } => match (work, self.filming.as_mut()) {
                        (SendWork::Frame(frame), Some(filming)) => filming.send(connection, frame),
                        (SendWork::Packets, Some(filming)) => filming.send_due(connection).await?,
                        // The camera closed.
                        _ => {
                            self.filming = None;
                            call_video::Sending::clear(connection).await?;
                        }
                    },
                    due = ticks.tick() => {
                        if due.elapsed() > STALLED {
                            // The ticks a stall skips pass in the timestamp
                            // all the same.
                            let skipped = due.elapsed().as_millis() / 20;
                            self.timestamp = self
                                .timestamp
                                .wrapping_add(skipped as u32 * FRAME as u32);
                            ticks.reset();
                        }
                        self.send(connection, sending,listener).await?;
                        // After a stall the ticks missed come at once, and
                        // the select may run them before the packets that
                        // came meanwhile are read: the speakers would then
                        // conceal audio that's sitting in the socket, and
                        // play it late afterwards.
                        self.drain_udp(connection, &mut datagram).await?;
                        self.hear(listener);
                        self.watching.repair(connection).await?;
                    }
                    _ = twcc_tick.tick() => {
                        if let Some(mut feedback) = self.twcc.build_feedback(
                            connection.ssrc,
                            self.twcc_media,
                            std::time::Instant::now(),
                        ) {
                            connection.transport.seal(&mut feedback, rtp::RTCP_CLEAR)?;
                            send_udp(&connection.udp, &feedback).await?;
                        }
                    }
                    _ = heartbeat.tick() => {
                        connection.heartbeat().await?;
                        self.secure(connection);
                    }
                    _ = keepalive.tick() => {
                        let mut packet = [0u8; 8];
                        packet[..4].copy_from_slice(&connection.ssrc.to_be_bytes());
                        send_udp(&connection.udp, &packet).await?;
                    }
                    message = receive(&mut connection.ws, &mut connection.seq) => {
                        let handled = connection.handle(message?).await?;
                        // DAVE's messages change the group, its code, and media keys.
                        self.secure(connection);
                        if connection.dave.take_keyframe_needed() {
                            self.watching.request_all_keyframes();
                            if let Some(filming) = self.filming.as_mut() {
                                filming.request_keyframe();
                            }
                        }
                        if let Some((op, data)) = handled {
                            if op == 6 && let Some(round_trip) = Connection::acked(&data) {
                                self.stats.ping(round_trip);
                                self.watching.set_round_trip(round_trip);
                            }
                            if op == 14
                                && let Some(codec) =
                                    data["video_codec"].as_str().and_then(rtp::Codec::from_name)
                                && connection.codec != Some(codec)
                            {
                                tracing::info!(?codec, "Discord switched the call's video codec");
                                connection.codec = Some(codec);
                            }
                            self.learn(op, &data);
                            if self.watching.learn(op, &data) {
                                self.watching.ask(connection).await?;
                            }
                        }
                    }
                    length = recv_udp(&connection.udp, &mut datagram) => {
                        let mut video = self.receive(connection, &datagram[..length?]).await?;
                        video |= self.drain_udp(connection, &mut datagram).await?;
                        if video {
                            self.watching.repair(connection).await?;
                        }
                    }
                }
            }
        }
        .await;
        result.unwrap_or_else(Ended::Dropped)
    }

    /// Waits, with no connection, for the call to move to another voice
    /// server, for [`MOVE_GRACE`]; orders meanwhile apply once it's there.
    /// Without a move it has ended.
    async fn wait_for_move(
        &mut self,
        connection: &Connection,
        orders: &mut mpsc::UnboundedReceiver<Order>,
    ) -> Ended {
        let given_up = tokio::time::sleep(MOVE_GRACE);
        tokio::pin!(given_up);
        loop {
            tokio::select! {
                order = orders.recv() => match order {
                    None | Some(Order::Leave) => return Ended::Left,
                    Some(Order::Move(to, reply)) => return Ended::Moved(to, reply),
                    // Announced on the new connection.
                    Some(Order::Film(camera)) => {
                        self.filming = camera.map(|camera| call_video::Sending::new(camera, connection.video));
                    }
                    Some(Order::Want(wants)) => self.watching.want(wants),
                    Some(Order::RequestKeyframe(user, ssrc, request)) => {
                        self.watching.request_keyframe(user, ssrc, request);
                    }
                },
                () = &mut given_up => return Ended::Left,
            }
        }
    }

    /// Notes whether frames leave end-to-end encrypted, and the group's
    /// privacy code.
    fn secure(&self, connection: &Connection) {
        self.stats
            .encryption(connection.dave.encrypting(), connection.dave.privacy_code());
    }

    /// Learns whose audio each SSRC carries from their speaking messages
    /// and their video ones. Someone already talking when Yapfast joins may
    /// send no speaking message again; their video message, sent for
    /// everyone in the call, names their audio too.
    fn learn(&mut self, op: u64, data: &Value) {
        let ssrc = match op {
            5 => &data["ssrc"],
            12 => &data["audio_ssrc"],
            _ => return,
        };
        if let (Some(user), Some(ssrc)) = (
            data["user_id"].as_str().and_then(|id| id.parse().ok()),
            ssrc.as_u64().filter(|&ssrc| ssrc != 0),
        ) {
            self.users.insert(ssrc as u32, user);
        }
    }

    /// Logs why a speaker's audio is dropped when the reason changes, and
    /// every 10 s while it lasts, since it otherwise vanishes unheard. The
    /// first dropped frame's size and Opus TOC byte tell silence from speech.
    fn report_drop(&mut self, ssrc: u32, reason: &str, dave: &Dave, frame: &[u8]) {
        let full = self.dropped.len() >= MAX_DROPPED;
        match self.dropped.get_mut(&ssrc) {
            Some((last, count)) if last == reason => {
                *count += 1;
                if *count % STILL_DROPPING == 0 {
                    tracing::info!(
                        ssrc,
                        reason,
                        dropped = *count,
                        dave = dave.status(),
                        "still dropping a speaker's audio in a call"
                    );
                }
            }
            // Packets can name any SSRC: past this many, a new one isn't
            // kept or logged.
            None if full => {}
            _ => {
                tracing::info!(
                    ssrc,
                    reason,
                    size = frame.len(),
                    toc = frame.first().copied(),
                    dave = dave.status(),
                    "dropping a speaker's audio in a call"
                );
                self.dropped.insert(ssrc, (reason.to_owned(), 1));
            }
        }
    }

    /// Sends 20 ms of the microphone while it plays, then five silent
    /// frames when it stops. Each call is a tick.
    async fn send(
        &mut self,
        connection: &mut Connection,
        sending: &Mutex<Option<Sending>>,
        listener: &Arc<dyn Listener>,
    ) -> Result<()> {
        let playing = prepare_outgoing(&mut self.pcm, sending, listener.as_ref());
        let marker = playing && !self.speaking;
        if marker {
            send_json(
                &mut connection.ws,
                5,
                json!({"speaking": MICROPHONE, "delay": 0, "ssrc": connection.ssrc}),
            )
            .await?;
            self.speaking = true;
        }
        if playing && self.encrypting != Some(connection.dave.encrypting()) {
            self.encrypting = Some(connection.dave.encrypting());
            tracing::info!(
                encrypting = connection.dave.encrypting(),
                dave = connection.dave.status(),
                "the call's microphone is sending"
            );
        }
        if playing {
            let length = self.encoder.encode_float(&self.pcm, &mut self.packet)?;
            let opus = &self.packet[..length];
            if let Some(payload) = connection.dave.encrypt_opus(opus) {
                self.transmit(connection, &payload, marker).await?;
            }
            self.silent = SILENT_FRAMES;
        } else if self.silent > 0 {
            if let Some(payload) = connection.dave.encrypt_opus(&SILENCE) {
                self.transmit(connection, &payload, false).await?;
            }
            self.silent -= 1;
            if self.silent == 0 {
                self.speaking = false;
                send_json(
                    &mut connection.ws,
                    5,
                    json!({"speaking": 0, "delay": 0, "ssrc": connection.ssrc}),
                )
                .await?;
            }
        }
        self.timestamp = self.timestamp.wrapping_add(FRAME as u32);
        Ok(())
    }

    async fn transmit(
        &mut self,
        connection: &mut Connection,
        payload: &[u8],
        marker: bool,
    ) -> Result<()> {
        let mut packet = rtp::opus_packet(
            connection.ssrc,
            self.sequence,
            self.timestamp,
            marker,
            payload,
        );
        self.sequence = self.sequence.wrapping_add(1);
        let clear = rtp::rtp_clear_len(&packet).unwrap_or(packet.len());
        connection.transport.seal(&mut packet, clear)?;
        send_udp(&connection.udp, &packet).await?;
        if !self.outbound_media_confirmed {
            self.outbound_media_confirmed = true;
            crate::connectivity::note_media_flow(true, false);
        }
        Ok(())
    }

    /// Drains queued UDP datagrams and reports whether any camera packets arrived.
    async fn drain_udp(
        &mut self,
        connection: &mut Connection,
        datagram: &mut [u8],
    ) -> Result<bool> {
        let mut video = false;
        for _ in 0..CATCH_UP {
            match connection.udp.try_recv(datagram) {
                Ok(length) => video |= self.receive(connection, &datagram[..length]).await?,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if is_transient_udp_error(&error) => {
                    tracing::debug!(%error, "ignoring transient UDP receive error");
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(video)
    }

    /// Queues a received Opus packet for its speaker, hands a camera's
    /// packet on, and reads RTCP about this account's packets: their loss,
    /// and what the camera's viewers ask of it. Returns whether the datagram
    /// belonged to an incoming camera stream.
    async fn receive(&mut self, connection: &mut Connection, datagram: &[u8]) -> Result<bool> {
        if rtp::is_rtcp(datagram) {
            if let Some(rtcp) = connection.transport.open(datagram, rtp::RTCP_CLEAR) {
                let ours = [connection.ssrc, connection.video];
                self.reported.learn(&self.stats, &rtcp, &ours);
                self.watching.sender_reports(&rtcp);
                if let Some(filming) = self.filming.as_mut() {
                    filming.feedback(connection, &rtcp).await?;
                }
            }
            return Ok(false);
        }
        let Some(clear) = rtp::rtp_clear_len(datagram) else {
            return Ok(false);
        };
        let Some(plain) = connection.transport.open(datagram, clear) else {
            return Ok(false);
        };
        let Some(packet) = rtp::parse(&plain) else {
            return Ok(false);
        };
        if !self.inbound_media_confirmed {
            self.inbound_media_confirmed = true;
            crate::connectivity::note_media_flow(false, true);
        }
        let arrived = Instant::now();
        self.record_transport(&plain, packet.ssrc, arrived.into_std());
        if packet.payload_type != rtp::OPUS {
            if packet.ssrc == connection.video || packet.ssrc == connection.rtx {
                return Ok(false);
            }
            return Ok(self.watching.receive(&packet, connection.codec, arrived));
        }
        // DAVE keys each sender's frames by who they are, which only the
        // voice gateway tells.
        let Some(&user) = self.users.get(&packet.ssrc) else {
            self.report_drop(
                packet.ssrc,
                "whose SSRC it is is unknown",
                &connection.dave,
                packet.payload,
            );
            return Ok(false);
        };
        // Silence passes in the clear even while sealed audio fails.
        let sealed = packet.payload.ends_with(&[0xfa, 0xfa]);
        let Some(opus) = connection.dave.decrypt_opus(user, packet.payload.to_vec()) else {
            let reason = connection.dave.unreadable.take().unwrap_or_default();
            self.report_drop(packet.ssrc, &reason, &connection.dave, packet.payload);
            // Its sequence number carried nothing to play, as Discord's
            // client, which plays by timestamp, takes a frame its decryptor
            // drops, rather than a frame lost to conceal.
            if let Some(speaker) = self.speakers.get_mut(&packet.ssrc) {
                speaker.skip(packet.sequence);
            }
            return Ok(false);
        };
        if sealed && let Some((reason, dropped)) = self.dropped.remove(&packet.ssrc) {
            tracing::info!(
                ssrc = packet.ssrc,
                user,
                reason,
                dropped,
                "hearing a speaker again in a call"
            );
        }
        let speaker = match self.speakers.entry(packet.ssrc) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => match Speaker::new(user) {
                Ok(speaker) => entry.insert(speaker),
                Err(error) => {
                    tracing::warn!(%error, "couldn't decode a speaker");
                    return Ok(false);
                }
            },
        };
        speaker.user = user;
        speaker.push(packet.sequence, opus);
        Ok(false)
    }

    fn record_transport(&mut self, plain: &[u8], ssrc: u32, arrived: std::time::Instant) {
        if let Some(sequence) = rtp::transport_sequence(plain) {
            // The sequence space covers the whole transport, including audio and RTX.
            self.twcc.record(sequence, arrived);
            self.twcc_media = ssrc;
        }
    }

    /// Plays everyone's next 20 ms, and forgets those long gone.
    fn hear(&mut self, listener: &Arc<dyn Listener>) {
        let now = std::time::Instant::now();
        self.speakers
            .retain(|_, speaker| now.duration_since(speaker.heard) < FORGET);
        let voices: Vec<(u64, &[i16])> = self
            .speakers
            .values_mut()
            .filter_map(|speaker| Some((speaker.user, speaker.next()?)))
            .collect();
        listener.tick(&voices);
    }
}

/// One speaker's audio on its way to the mix: packets in order, waiting a
/// little for those that come late, and decoded one 20 ms frame a tick.
struct Speaker {
    user: u64,
    decoder: opus::Decoder,
    /// Packets by sequence number, oldest first. An empty one is a packet
    /// end-to-end encryption dropped, which plays as nothing.
    waiting: VecDeque<(u16, Vec<u8>)>,
    /// The sequence number to play next, while playing.
    next: Option<u16>,
    /// Packets missing in a row.
    missing: u8,
    /// Whether the packets wait longer than their lateness needs, as a
    /// sender whose clock runs fast makes them.
    surplus: Surplus,
    /// The last packet decoded, interleaved stereo: room for the longest an
    /// Opus packet can be, 120 ms. Voice comes in 20 ms packets, but music
    /// bots that pass a source's Opus through can send 40 or 60 ms ones.
    pcm: Vec<i16>,
    /// What of `pcm` is still to play, 20 ms a tick.
    left: std::ops::Range<usize>,
    heard: std::time::Instant,
}

/// The most samples per channel an Opus packet decodes to: 120 ms.
const LONGEST: usize = FRAME * 6;

/// Interleaved channels of received audio.
const CHANNELS: usize = crate::voice::CHANNELS as usize;

/// Fades the start of a skipped frame, which carries on from what played
/// before it, into the start of the frame that plays instead.
fn splice(skipped: &[i16], into: &mut [i16]) {
    for (at, (sample, old)) in into.iter_mut().zip(skipped).enumerate() {
        let weight = (at / CHANNELS) as f32 / SPLICE as f32;
        *sample = (f32::from(*old) * (1.0 - weight) + f32::from(*sample) * weight).round() as i16;
    }
}

/// Whether sequence number `a` comes before `b`, across wrapping.
fn before(a: u16, b: u16) -> bool {
    a != b && b.wrapping_sub(a) < 0x8000
}

impl Speaker {
    fn new(user: u64) -> Result<Self> {
        Ok(Self {
            user,
            decoder: opus::Decoder::new(crate::voice::CHANNELS)?,
            waiting: VecDeque::with_capacity(MOST + 1),
            next: None,
            missing: 0,
            surplus: Surplus::with_cushion(START - 1),
            pcm: vec![0; LONGEST * usize::from(crate::voice::CHANNELS)],
            left: 0..0,
            heard: std::time::Instant::now(),
        })
    }

    fn push(&mut self, sequence: u16, opus: Vec<u8>) {
        self.heard = std::time::Instant::now();
        self.insert(sequence, opus);
    }

    /// Notes that packet `sequence` came but has nothing to play, so it
    /// isn't concealed as lost: senders' packets that end-to-end encryption
    /// drops, which can come many to a frame.
    fn skip(&mut self, sequence: u16) {
        self.insert(sequence, Vec::new());
    }

    fn insert(&mut self, sequence: u16, opus: Vec<u8>) {
        if self.next.is_some_and(|next| before(sequence, next)) {
            return;
        }
        let at = self
            .waiting
            .iter()
            .rposition(|(waiting, _)| !before(sequence, *waiting))
            .map_or(0, |at| at + 1);
        if at > 0 && self.waiting[at - 1].0 == sequence {
            // A packet with something to play takes a skipped one's place.
            if self.waiting[at - 1].1.is_empty() {
                self.waiting[at - 1].1 = opus;
            }
            return;
        }
        self.waiting.insert(at, (sequence, opus));
        // Skipped packets don't count, as they hold nothing to wait for,
        // but a run of them is bounded too.
        while self.queued() > MOST || self.waiting.len() > MOST * 4 {
            self.waiting.pop_front();
            self.next = self.waiting.front().map(|(sequence, _)| *sequence);
        }
    }

    /// The packets waiting with something to play.
    fn queued(&self) -> usize {
        self.waiting
            .iter()
            .filter(|(_, opus)| !opus.is_empty())
            .count()
    }

    /// The next 20 ms, or nothing while waiting to start or once stopped.
    fn next(&mut self) -> Option<&[i16]> {
        if self.left.is_empty() {
            let samples = self.decode_next()?;
            self.left = 0..samples * usize::from(crate::voice::CHANNELS);
        }
        let start = self.left.start;
        let end = self
            .left
            .end
            .min(start + FRAME * usize::from(crate::voice::CHANNELS));
        self.left.start = end;
        Some(&self.pcm[start..end])
    }

    /// Decodes the next packet into `pcm`, or conceals a missing one, and
    /// says how many samples per channel it made.
    fn decode_next(&mut self) -> Option<usize> {
        let frame = FRAME * usize::from(crate::voice::CHANNELS);
        let next = match self.next {
            Some(next) => next,
            None if self.queued() >= START => self.waiting.front()?.0,
            None => return None,
        };
        let mut next = next;
        loop {
            match self.waiting.front() {
                Some((sequence, _)) if before(*sequence, next) => {}
                // Skipped: the one after plays in its place.
                Some((sequence, opus)) if *sequence == next && opus.is_empty() => {
                    next = next.wrapping_add(1);
                }
                _ => break,
            }
            self.waiting.pop_front();
        }
        self.next = Some(next);
        let decoded = match self.waiting.front() {
            Some((sequence, _)) if *sequence == next => {
                self.missing = 0;
                let mut decoded = self.decode(next);
                if let Ok(samples) = decoded
                    && self.skips(samples)
                {
                    let mut skipped = [0i16; SPLICE * CHANNELS];
                    skipped.copy_from_slice(&self.pcm[..SPLICE * CHANNELS]);
                    decoded = self.decode(next.wrapping_add(1));
                    if decoded.is_ok() {
                        splice(&skipped, &mut self.pcm);
                    }
                }
                decoded
            }
            waiting => {
                self.missing = self.missing.saturating_add(1);
                if self.missing >= GONE && waiting.is_none() {
                    // Stopped talking: wait for them to start again.
                    self.next = None;
                    self.missing = 0;
                    self.surplus = Surplus::with_cushion(START - 1);
                    return None;
                }
                match waiting {
                    // Nothing after it has come either: it's late rather
                    // than lost, so it plays next. Each frame concealed so
                    // makes the queue a frame longer, as far as the packets'
                    // lateness, or the sender's slow clock, needs.
                    None => self.decoder.conceal(&mut self.pcm[..frame]),
                    // The next packet carries this one's forward error
                    // correction.
                    Some((sequence, opus))
                        if *sequence == next.wrapping_add(1) && !opus.is_empty() =>
                    {
                        self.next = Some(next.wrapping_add(1));
                        self.decoder.decode(opus, &mut self.pcm[..frame], true)
                    }
                    Some(_) => {
                        self.next = Some(next.wrapping_add(1));
                        self.decoder.conceal(&mut self.pcm[..frame])
                    }
                }
            }
        };
        match decoded {
            Ok(samples) => Some(samples),
            Err(error) => {
                tracing::debug!(%error, "a call's audio packet didn't decode");
                None
            }
        }
    }

    /// Decodes packet `sequence`, the first waiting, into `pcm`.
    fn decode(&mut self, sequence: u16) -> Result<usize> {
        let (_, opus) = self.waiting.pop_front().expect("a waiting packet");
        self.next = Some(sequence.wrapping_add(1));
        let decoded = self.decoder.decode(&opus, &mut self.pcm, false);
        if decoded.is_err() {
            tracing::debug!(
                sequence,
                length = opus.len(),
                head = ?&opus[..opus.len().min(12)],
                tail = ?&opus[opus.len().saturating_sub(4)..],
                "an undecodable call audio packet"
            );
        }
        decoded
    }

    /// Counts what waits after a packet was taken, beyond the 40 ms that
    /// waits once playing starts, and says whether to skip
    /// the frame it decoded to, `samples` long, for the one after.
    fn skips(&mut self, samples: usize) -> bool {
        self.surplus.note(self.queued());
        let following = self.next.is_some_and(|next| {
            self.waiting
                .front()
                .is_some_and(|(sequence, opus)| *sequence == next && !opus.is_empty())
        });
        // A long packet, as music bots send, would skip more than a frame.
        if !following || samples != FRAME {
            return false;
        }
        let played = &self.pcm[..samples * usize::from(crate::voice::CHANNELS)];
        self.surplus.skips(|| {
            let power = played
                .iter()
                .map(|sample| (f32::from(*sample) / 32768.0).powi(2))
                .sum::<f32>()
                / played.len() as f32;
            power < QUIET
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_mix_has_a_clock_when_the_gate_is_shut_and_no_old_pcm() {
        struct Inject(AtomicBool);
        impl Listener for Inject {
            fn disconnected(&self, _: &str) {}
            fn tick(&self, _: &[(u64, &[i16])]) {}
            fn outgoing(&self, pcm: &mut [f32], playing: bool) -> bool {
                if self.0.load(Ordering::Relaxed) {
                    for sample in pcm {
                        *sample += 0.125;
                    }
                    true
                } else {
                    playing
                }
            }
        }
        let listener = Inject(AtomicBool::new(true));
        let mic = Mutex::new(None);
        let mut data = [1.; 2 * FRAME];
        assert!(prepare_outgoing(&mut data, &mic, &listener));
        assert!(data.iter().all(|&x| x == 0.125));
        let playing = Arc::new(AtomicBool::new(true));
        *lock(&mic) = Some(Sending {
            buffer: Arc::new(Mutex::new(VecDeque::from([0.25, 0.5]))),
            playing: playing.clone(),
        });
        assert!(prepare_outgoing(&mut data, &mic, &listener));
        assert_eq!(&data[..6], &[0.375, 0.375, 0.625, 0.625, 0.125, 0.125]);
        playing.store(false, Ordering::Relaxed);
        listener.0.store(false, Ordering::Relaxed);
        assert!(!prepare_outgoing(&mut data, &mic, &listener));
        assert_eq!(data, [0.; FRAME * 2]);
    }

    fn tone(encoder: &mut opus::Encoder, frame: usize) -> Vec<u8> {
        let pcm: Vec<f32> = (0..FRAME)
            .map(|at| {
                ((frame * FRAME + at) as f32 * 330.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5
            })
            .collect();
        let mut packet = vec![0; 1500];
        let length = encoder.encode_float(&pcm, &mut packet).unwrap();
        packet.truncate(length);
        packet
    }

    #[test]
    fn a_speaker_waits_reorders_conceals_and_stops() {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        let packets: Vec<Vec<u8>> = (0..8).map(|frame| tone(&mut encoder, frame)).collect();
        // Two packets aren't enough to start.
        speaker.push(65_534, packets[0].clone());
        speaker.push(65_535, packets[1].clone());
        assert!(speaker.next().is_none(), "waits for 60 ms");
        // The fourth arrives before the third, across the wrap.
        speaker.push(1, packets[3].clone());
        speaker.push(0, packets[2].clone());
        for _ in 0..4 {
            assert_eq!(speaker.next().map(<[i16]>::len), Some(FRAME * 2));
        }
        assert!(speaker.waiting.is_empty());
        // A packet that comes too late is dropped, not played.
        speaker.push(65_535, packets[1].clone());
        assert!(speaker.waiting.is_empty());
        // Packet 2 is lost: it's concealed from packet 3's error correction.
        speaker.push(3, packets[5].clone());
        assert!(speaker.next().is_some(), "packet 2, rebuilt");
        assert!(speaker.next().is_some(), "packet 3");
        // Then silence: concealed briefly, then the speaker stops.
        let played = std::iter::from_fn(|| speaker.next().map(|_| ())).count();
        assert_eq!(played, usize::from(GONE) - 1);
        assert!(speaker.next.is_none());
    }

    #[test]
    fn the_end_of_speech_plays_to_the_last_frame() {
        // 1.5 s of speech, a word dying away at -45 dBFS, then the five
        // silent frames Discord's clients send as they stop, one packet a
        // tick. None is skipped: the 40 ms waiting is the cushion, not a
        // surplus, and the dying word isn't quiet enough to go unheard.
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        let mut packets: Vec<Vec<u8>> = (0..75).map(|frame| tone(&mut encoder, frame)).collect();
        for frame in 75..78 {
            let pcm: Vec<f32> = (0..FRAME)
                .map(|at| ((frame * FRAME + at) as f32 * 0.04).sin() * 0.008)
                .collect();
            let mut packet = vec![0; 1500];
            let length = encoder.encode_float(&pcm, &mut packet).unwrap();
            packet.truncate(length);
            packets.push(packet);
        }
        packets.extend(std::iter::repeat_n(
            SILENCE.to_vec(),
            usize::from(SILENT_FRAMES),
        ));
        let mut played = 0;
        for tick in 0..packets.len() + 20 {
            if let Some(packet) = packets.get(tick) {
                speaker.push(tick as u16, packet.clone());
            }
            played += usize::from(speaker.next().is_some());
        }
        // Then concealed briefly before the speaker stops.
        assert_eq!(played, packets.len() + usize::from(GONE) - 1);
    }

    #[test]
    fn a_late_packet_is_concealed_then_played() {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        let packets: Vec<Vec<u8>> = (0..5).map(|frame| tone(&mut encoder, frame)).collect();
        for sequence in 0..3 {
            speaker.push(sequence, packets[usize::from(sequence)].clone());
        }
        for _ in 0..3 {
            assert!(speaker.next().is_some());
        }
        // Packet 3 is late: its 20 ms is concealed rather than silent.
        let concealed = speaker.next().expect("a concealed frame");
        assert!(concealed.iter().any(|sample| *sample != 0));
        // It comes, and plays next, with packet 4 waiting behind it.
        speaker.push(3, packets[3].clone());
        speaker.push(4, packets[4].clone());
        assert!(speaker.next().is_some());
        assert_eq!(speaker.next, Some(4));
        assert_eq!(speaker.waiting.len(), 1);
    }

    #[test]
    fn a_skipped_frame_fades_into_the_next() {
        let skipped = [1000i16; SPLICE * CHANNELS];
        let mut next = vec![-1000i16; FRAME * CHANNELS];
        splice(&skipped, &mut next);
        assert_eq!(&next[..2], &[1000, 1000]);
        assert!(next.windows(2).all(|pair| pair[1] <= pair[0]), "no jump");
        assert!(
            next[SPLICE * CHANNELS..]
                .iter()
                .all(|sample| *sample == -1000)
        );
    }

    #[test]
    fn a_long_packet_plays_over_as_many_ticks() {
        // A music bot passing a source's Opus through can send 60 ms
        // packets: each plays as three 20 ms frames, then the next.
        let mut encoder = opus::Encoder::new(2, opus::Application::Audio, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        let music: Vec<f32> = (0..FRAME * 3 * 2)
            .map(|at| (at as f32 * 0.01).sin() * 0.25)
            .collect();
        for sequence in 0..START as u16 {
            let mut packet = vec![0; 4000];
            let length = encoder.encode_float(&music, &mut packet).unwrap();
            packet.truncate(length);
            speaker.push(sequence, packet);
        }
        for tick in 0..START * 3 {
            assert_eq!(
                speaker.next().map(<[i16]>::len),
                Some(FRAME * 2),
                "tick {tick}"
            );
            assert_eq!(speaker.waiting.len(), START - 1 - tick / 3);
        }
    }

    #[test]
    fn learns_whose_audio_from_speaking_and_video_messages() {
        let frames = Arc::default();
        let mut media = Media::new(frames, Arc::default()).unwrap();
        media.learn(5, &json!({"user_id": "7", "ssrc": 100, "speaking": 1}));
        // Already talking when Yapfast joined: only op 12 names their audio.
        media.learn(
            12,
            &json!({"user_id": "8", "audio_ssrc": 200, "video_ssrc": 0, "streams": []}),
        );
        media.learn(
            12,
            &json!({"user_id": "9", "audio_ssrc": 0, "video_ssrc": 0}),
        );
        assert_eq!(media.users, HashMap::from([(100, 7), (200, 8)]));
    }

    #[test]
    fn call_twcc_tracks_audio_and_video_in_one_feedback() {
        let mut media = Media::new(Arc::default(), Arc::default()).unwrap();
        let now = std::time::Instant::now();
        let arrival = |media: &mut Media, payload_type, sequence: u8, ssrc: u8| {
            let bytes = [
                0x90,
                payload_type,
                0,
                sequence,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                ssrc,
                0xbe,
                0xde,
                0,
                1,
                0x51,
                0,
                sequence,
                0,
                1,
            ];
            let packet = rtp::parse(&bytes).unwrap();
            media.record_transport(&bytes, packet.ssrc, now);
        };
        arrival(&mut media, rtp::OPUS, 10, 11);
        arrival(&mut media, rtp::H264, 12, 22);
        let poll = now + TWCC_INTERVAL;
        let feedback = media
            .twcc
            .build_feedback(7, media.twcc_media, poll)
            .unwrap();
        assert_eq!(feedback[0] & !0x20, 0x8f);
        assert_eq!(feedback[1], 205);
        assert_eq!(&feedback[4..12], &[0, 0, 0, 7, 0, 0, 0, 22]);
        assert_eq!(&feedback[12..16], &[0, 10, 0, 3]);
        assert!(
            media
                .twcc
                .build_feedback(7, media.twcc_media, poll)
                .is_none()
        );
        media.reset();
        arrival(&mut media, rtp::AV1, 12, 33);
        let fresh = media
            .twcc
            .build_feedback(7, media.twcc_media, poll)
            .unwrap();
        assert_eq!(&fresh[12..16], &[0, 12, 0, 1]);
        assert_eq!(
            fresh[19], 0,
            "a new transport starts its own feedback numbering"
        );
    }

    #[test]
    fn call_offers_av1_for_receive_and_keeps_h264_for_send() {
        let offered = codecs();
        let find = |name: &str| {
            offered
                .as_array()
                .unwrap()
                .iter()
                .find(|codec| codec["name"] == name)
                .unwrap()
        };
        assert_eq!(find("H264")["encode"], true);
        assert_eq!(find("H264")["priority"], 1000);
        assert_eq!(find("AV1")["encode"], false);
        assert_eq!(find("AV1")["decode"], true);
        assert_eq!(find("AV1")["priority"], 3000);
        assert_eq!(find("AV1")["payload_type"], rtp::AV1);
        assert_eq!(find("AV1")["rtx_payload_type"], rtp::AV1_RTX);
        let with_hevc = codecs_for(&[
            rtp::Codec::H264,
            rtp::Codec::Vp8,
            rtp::Codec::Av1,
            rtp::Codec::H265,
        ]);
        let h265 = with_hevc
            .as_array()
            .unwrap()
            .iter()
            .find(|codec| codec["name"] == "H265")
            .unwrap();
        assert_eq!(h265["encode"], false);
        assert_eq!(h265["decode"], true);
        assert_eq!(h265["priority"], 4000);
        assert_eq!(h265["payload_type"], rtp::H265);
        assert_eq!(h265["rtx_payload_type"], rtp::H265_RTX);
    }

    /// Plays `seconds` of someone talking without a pause, their packets
    /// sent `ppm` slower than the ticks (faster if negative) and each
    /// arriving up to `jitter` ms late, and returns how many came too late
    /// to play and the most that waited.
    fn talk_without_a_pause(ppm: f64, jitter: u64, seconds: u64) -> (usize, usize) {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        // Speech has quiet moments: 60 ms in every 200 here.
        let packets: Vec<Vec<u8>> = (0..50)
            .map(|frame| {
                if frame % 10 >= 7 {
                    let mut packet = vec![0; 1500];
                    let length = encoder.encode_float(&[0.0; FRAME], &mut packet).unwrap();
                    packet.truncate(length);
                    packet
                } else {
                    tone(&mut encoder, frame)
                }
            })
            .collect();
        let mut random = 12_345u64;
        let mut arrivals: Vec<(u64, u16)> = (0..seconds * 50)
            .map(|index| {
                random = random
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                let late = (random >> 33) % (jitter * 1000 + 1);
                let sent = (index as f64 * 20_000.0 * (1.0 + ppm * 1e-6)) as u64;
                (sent + late, index as u16)
            })
            .collect();
        arrivals.sort();
        let (mut late, mut most) = (0, 0);
        let mut arrivals = arrivals.into_iter().peekable();
        for tick in 0..seconds * 50 {
            while let Some((_, sequence)) = arrivals.next_if(|(at, _)| *at <= tick * 20_000) {
                if speaker.next.is_some_and(|next| before(sequence, next)) {
                    late += 1;
                }
                speaker.push(sequence, packets[usize::from(sequence) % 50].clone());
            }
            most = most.max(speaker.waiting.len());
            speaker.next();
        }
        (late, most)
    }

    #[test]
    fn a_slow_senders_clock_doesnt_make_them_choppy() {
        // A sound card 50 ppm slow takes 90 ms in 30 minutes; 2000 ppm
        // takes as much in 45 s.
        let (late, _) = talk_without_a_pause(2000.0, 15, 120);
        assert!(late < 10, "{late} packets came too late to play");
    }

    #[test]
    fn a_fast_senders_clock_doesnt_build_up_delay() {
        let (_, most) = talk_without_a_pause(-2000.0, 15, 120);
        assert!(most <= START + 2, "{most} packets waited");
    }

    /// A sender whose every other packet end-to-end encryption drops, as a
    /// user's log showed for hours, plays a frame a tick, not half speed.
    #[test]
    fn dropped_packets_play_as_nothing_rather_than_lost() {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        for frame in 0..10u16 {
            speaker.push(frame * 2, tone(&mut encoder, usize::from(frame)));
            speaker.skip(frame * 2 + 1);
        }
        for tick in 0..10 {
            assert!(speaker.next().is_some(), "tick {tick}");
        }
        // All ten played; only the last skipped packet is left, which the
        // next tick passes over.
        assert_eq!(speaker.queued(), 0, "{:?}", speaker.waiting);
        assert_eq!(speaker.next, Some(19));
    }

    /// A burst of dropped packets between two frames, as at the start of
    /// people's speech in that log, neither pushes frames out of the queue
    /// nor plays as half a second concealed.
    #[test]
    fn a_burst_of_dropped_packets_keeps_the_frames_around_it() {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        speaker.push(0, tone(&mut encoder, 0));
        for sequence in 1..=30 {
            speaker.skip(sequence);
        }
        for (frame, sequence) in (31..34).enumerate() {
            speaker.push(sequence, tone(&mut encoder, frame + 1));
        }
        assert_eq!(speaker.queued(), 4);
        for _ in 0..4 {
            assert!(speaker.next().is_some());
        }
        assert!(speaker.waiting.is_empty(), "{:?}", speaker.waiting);
        // A packet that comes after its sequence number was skipped plays.
        speaker.skip(34);
        speaker.push(34, tone(&mut encoder, 5));
        assert_eq!(speaker.queued(), 1);
        // Skipped ones alone don't start a speaker.
        let mut quiet = Speaker::new(8).unwrap();
        for sequence in 0..10 {
            quiet.skip(sequence);
        }
        assert!(quiet.next().is_none());
    }

    #[test]
    fn a_long_stall_keeps_only_the_newest() {
        let mut encoder = opus::Encoder::new(1, opus::Application::Voice, BITRATE).unwrap();
        let mut speaker = Speaker::new(7).unwrap();
        let packet = tone(&mut encoder, 0);
        for sequence in 0..(MOST as u16 + 10) {
            speaker.push(sequence, packet.clone());
        }
        assert_eq!(speaker.waiting.len(), MOST);
        assert_eq!(
            speaker.waiting.front().map(|(sequence, _)| *sequence),
            Some(10)
        );
    }

    #[tokio::test]
    async fn race_orders_interrupts_stalled_reconnect_on_move_and_leave() {
        let mut media = Media::new(Arc::default(), Arc::default()).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let identity = Identity {
            endpoint: "voice.example".into(),
            server_id: "1".into(),
            user_id: "2".into(),
            session_id: "s".into(),
            token: "t".into(),
            streams: json!([]),
            user: 2,
            group: 3,
        };
        let (reply_tx, _reply_rx) = oneshot::channel();
        tx.send(Order::Want(HashMap::from([(9, (100, 1280 * 720))])))
            .unwrap();
        tx.send(Order::Move(identity, reply_tx)).unwrap();
        let outcome = race_orders(std::future::pending::<()>(), &mut media, 42, &mut rx).await;
        assert!(matches!(outcome, Err(Ended::Moved(id, _)) if id.endpoint == "voice.example"));

        tx.send(Order::Leave).unwrap();
        let outcome = race_orders(std::future::pending::<()>(), &mut media, 42, &mut rx).await;
        assert!(matches!(outcome, Err(Ended::Left)));
    }
}
