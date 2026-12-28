//! One persistent voice connection, owned by a native thread rather than the UI.
//! Matrix calls live in `matrix_voice` and Discord calls in `discord_voice`;
//! this module runs whichever one is joined, and lists the devices both use.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use anyhow::{Context, Result};
use livekit::PlatformAudio;
use tokio::sync::{mpsc, watch};
#[cfg(feature = "discord")]
use yapfast_discord::service::Discord;

#[cfg(feature = "matrix")]
use crate::session::SessionLease;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Disconnected,
    Joining,
    Connected,
    Reconnecting,
    Leaving,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub id: String,
    pub user: String,
    /// Who they are across calls, by Discord user id or Matrix user id, as
    /// [`crate::volume`] remembers them.
    pub person: String,
    pub local: bool,
    pub muted: bool,
    /// Not hearing the call. MatrixRTC doesn't share this, so in Yapfast calls
    /// only this account's own shows.
    pub deafened: bool,
    /// Muted or deafened by a Discord server, which shows in red; `muted`
    /// and `deafened` say so too.
    pub server_muted: bool,
    pub server_deafened: bool,
    pub speaking: bool,
    /// False after this participant's media connection disappeared, for
    /// example when their client crashed. Their membership stays listed until
    /// it expires. A participant who never unmuted shows no media connection.
    pub connected: bool,
    /// Why audio may not flow with this participant, if Yapfast can tell.
    pub problem: Option<String>,
    /// Sharing their screen.
    pub streaming: bool,
    /// Their camera, while it's on and the call can show it.
    pub video: Option<crate::picture::Feed>,
    /// The address of their avatar; see [`crate::chat::DiscordCommand::Pictures`].
    pub avatar: Option<String>,
    /// The RGB colour of their name from their highest coloured role in the
    /// server, when this is a server call and their roles are known.
    pub color: Option<u32>,
}

/// Sharing this account's screen in the call.
#[derive(Clone, Debug)]
pub struct Sharing {
    pub phase: SharePhase,
    /// What's being shared, as the UI previews it.
    pub frames: Arc<crate::frames::Frames>,
    /// Who watches it, by user id, as Discord lists them.
    pub viewers: Vec<String>,
}

/// Watching someone's stream in the call.
#[derive(Clone, Debug)]
pub struct Watching {
    /// Their user id, as in [`Participant::id`].
    pub user: String,
    pub name: String,
    /// Until the first picture shows.
    pub opening: bool,
    /// Their stream's pictures, once the worker has started.
    pub frames: Option<Arc<crate::frames::Frames>>,
    /// Who watches it, this account included, by user id, as Discord lists
    /// them.
    pub viewers: Vec<String>,
}

/// Result of saving an Instant Replay clip from a watched Go Live stream or local share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipNotice {
    pub id: u64,
    /// Target stream identifier (`"__local__"` or remote user ID; empty if unknown/unselected).
    pub target: String,
    pub ok: bool,
    pub path: Option<PathBuf>,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// How large a shared screen is sent, as Discord's client offers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    P720,
    #[default]
    P1080,
    /// The screen's own size, up to 4K.
    Source,
}

/// How a screen is shared: chosen before going live, and remembered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct StreamQuality {
    pub resolution: Resolution,
    /// Frames a second: 15, 30 or 60.
    pub fps: u32,
    /// A sharper picture from more of the encoder's work, at about twice
    /// the CPU.
    #[serde(default)]
    pub high_quality: bool,
}

impl Default for StreamQuality {
    fn default() -> Self {
        Self {
            resolution: Resolution::P1080,
            fps: 30,
            high_quality: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharePhase {
    /// The system's dialog is asking what to share.
    Choosing,
    /// Captured, while Discord starts the stream and the video connects.
    Starting,
    /// Others in the call can watch.
    Live,
    /// Capture continues while the sending connection recovers.
    Reconnecting,
}

/// How the call's connection is doing, as Discord's client shows it: the
/// pings over the last few minutes, oldest first, in milliseconds; the
/// percentage of this account's packets lost on the way; and the voice
/// privacy code, 30 digits, while the call is end-to-end encrypted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkStats {
    pub pings: Vec<u16>,
    pub loss: Option<f32>,
    pub privacy_code: Option<String>,
    /// The screen this account shares, while it's live.
    pub stream: Option<StreamStats>,
}

/// How this account's shared screen goes out, as its stream worker reports
/// it each second: the encoder ("h264_nvenc", "x264"), the codec Discord
/// chose ("H264"), the size and frame rate sent, the kbit/s aimed for and
/// sent in the last second, and the keyframes viewers asked for and the
/// packets resent to them since the stream started.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct StreamStats {
    pub engine: String,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub target_kbps: u32,
    pub sent_kbps: u32,
    pub keyframe_requests: u64,
    pub resent: u64,
}

/// Explicit lifecycle stage for a watched Go Live stream so transport
/// reconnection is never conflated with restored video playback.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum StreamPhase {
    #[default]
    Connecting,
    ReceivingMedia,
    WaitingForKeyframe,
    Decoding,
    Recovering,
    Displaying,
    Hidden,
    SenderPaused,
    Ended,
    Failed,
}

/// Decoded stream diagnostics for a watched Go Live stream, reported once a second.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct WatchStats {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// Honest consumed FPS (frames taken by the UI converter in the last second).
    /// Decays to `0` when stalled or when the UI consumer stops taking frames.
    pub fps: u32,
    pub kbps: u32,
    pub phase: StreamPhase,
    pub decoded_fps: u32,
    pub published_fps: u32,
    pub consumed_fps: u32,
    pub assembled_frames: u64,
    pub decoded_frames: u64,
    pub published_frames: u64,
    pub consumed_frames: u64,
    pub frame_age_ms: u64,
    pub last_picture_age_ms: u64,
    pub packets_lost: u64,
    pub overwritten_frames: u64,
    pub dropped_frames: u64,
    pub decoder_queue: u32,
    pub publish_errors: u64,
}

impl WatchStats {
    /// Compact label for the viewer badge, e.g. `H264 · 1920×1080 · 60 FPS · 4.2 Mbps`.
    pub fn format_label(&self) -> String {
        let rate = if self.kbps >= 1000 {
            format!("{:.1} Mbps", f64::from(self.kbps) / 1000.0)
        } else {
            format!("{} kbps", self.kbps)
        };
        let shown_fps = self.fps;
        if self.width == 0 || self.height == 0 {
            return match self.phase {
                StreamPhase::Connecting => "Connecting…".into(),
                StreamPhase::WaitingForKeyframe => "Waiting for keyframe…".into(),
                StreamPhase::Recovering => "Recovering…".into(),
                StreamPhase::SenderPaused => "Paused".into(),
                _ => rate,
            };
        }
        format!(
            "{} · {}×{} · {} FPS · {}",
            self.codec, self.width, self.height, shown_fps, rate
        )
    }

    /// Detailed multi-stage diagnostics line for the expandable stream inspector.
    pub fn format_details(&self, ru: bool) -> String {
        let phase_str = match (self.phase, ru) {
            (StreamPhase::Connecting, false) => "Connecting",
            (StreamPhase::Connecting, true) => "Подключение",
            (StreamPhase::ReceivingMedia, false) => "Receiving media",
            (StreamPhase::ReceivingMedia, true) => "Приём медиа",
            (StreamPhase::WaitingForKeyframe, false) => "Waiting for keyframe",
            (StreamPhase::WaitingForKeyframe, true) => "Ожидание ключевого кадра",
            (StreamPhase::Decoding, false) => "Decoding",
            (StreamPhase::Decoding, true) => "Декодирование",
            (StreamPhase::Recovering, false) => "Recovering",
            (StreamPhase::Recovering, true) => "Восстановление",
            (StreamPhase::Displaying, false) => "Picture available",
            (StreamPhase::Displaying, true) => "Кадр доступен",
            (StreamPhase::Hidden, false) => "Hidden",
            (StreamPhase::Hidden, true) => "Скрыт",
            (StreamPhase::SenderPaused, false) => "Sender paused",
            (StreamPhase::SenderPaused, true) => "Пауза у стримера",
            (StreamPhase::Ended, false) => "Ended",
            (StreamPhase::Ended, true) => "Завершён",
            (StreamPhase::Failed, false) => "Failed",
            (StreamPhase::Failed, true) => "Ошибка",
        };
        let totals = if ru {
            format!(
                "собрано: {} · пропуски: {} · ошибки записи: {}",
                self.assembled_frames, self.dropped_frames, self.publish_errors
            )
        } else {
            format!(
                "assembled: {} · drops: {} · write errors: {}",
                self.assembled_frames, self.dropped_frames, self.publish_errors
            )
        };
        if ru {
            format!(
                "{phase_str} · {totals} · дек: {} FPS · публ: {} FPS · конв: {} FPS · возр: {} мс · потери: {} · перез: {} · оч: {}",
                self.decoded_fps,
                self.published_fps,
                self.consumed_fps,
                self.frame_age_ms,
                self.packets_lost,
                self.overwritten_frames,
                self.decoder_queue
            )
        } else {
            format!(
                "{phase_str} · {totals} · dec: {} FPS · pub: {} FPS · conv: {} FPS · age: {} ms · lost: {} · over: {} · q: {}",
                self.decoded_fps,
                self.published_fps,
                self.consumed_fps,
                self.frame_age_ms,
                self.packets_lost,
                self.overwritten_frames,
                self.decoder_queue
            )
        }
    }
}

/// Reads the call's [`LinkStats`], which the call measures all along and
/// the UI copies out only while it shows them.
#[derive(Clone)]
pub struct Link(Arc<dyn Fn() -> LinkStats + Send + Sync>);

impl Link {
    pub fn new(read: impl Fn() -> LinkStats + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }

    pub fn read(&self) -> LinkStats {
        (self.0)()
    }
}

impl std::fmt::Debug for Link {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Link")
    }
}

/// How good the call's connection is, as Discord's client grades it for its
/// signal icon.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Quality {
    #[default]
    Unknown,
    Fine,
    Average,
    Bad,
}

impl Quality {
    /// Bad past 500 ms or 10% of packets lost, average past 250 ms or 5%.
    pub fn of(ping: Option<u16>, loss: Option<f32>) -> Self {
        let loss = loss.unwrap_or(0.0);
        match ping {
            None => Self::Unknown,
            Some(ping) if ping > 500 || loss > 10.0 => Self::Bad,
            Some(ping) if ping > 250 || loss > 5.0 => Self::Average,
            Some(_) => Self::Fine,
        }
    }
}

/// This account's camera in a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CameraPhase {
    #[default]
    Off,
    /// Opening the camera, until its first picture.
    Starting,
    /// Filming into the call.
    On,
}

#[derive(Clone, Debug)]
pub struct State {
    pub media: crate::media_fx::Status,
    pub stream_revision: u64,
    pub phase: Phase,
    pub room: Option<String>,
    pub name: String,
    pub muted: bool,
    pub deafened: bool,
    /// Whether the microphone was already muted before entering deafen, so
    /// undeafening restores the mic only when it was live beforehand.
    pub muted_before_deafen: bool,
    /// Reports deafened+muted to Discord Gateway while leaving local audio open.
    pub fake_deafen: bool,
    pub participants: Vec<Participant>,
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    pub cameras: Vec<Device>,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    /// The chosen camera's id; none for the first one.
    pub camera: Option<String>,
    pub error: Option<String>,
    pub error_id: u64,
    /// Latest Instant Replay clip save outcome, mirrored from `clip_notices`.
    pub clip_notice: Option<ClipNotice>,
    /// Bounded queue of recent Instant Replay clip notices for independent streams.
    pub clip_notices: std::collections::VecDeque<ClipNotice>,
    /// A problem that leaves the call usable, such as a participant who has
    /// not received this device's audio key.
    pub warning: Option<String>,
    pub sharing: Option<Sharing>,
    pub watching: Vec<Watching>,
    /// User ids of watched streams currently reconnecting.
    pub reconnecting_watches: Vec<String>,
    /// Latest decoded viewer diagnostics per watched stream user id.
    pub watch_stats: std::collections::HashMap<String, WatchStats>,
    /// How the next screen share is sent.
    pub quality: StreamQuality,
    /// This account's camera, turned on or starting.
    pub camera_phase: CameraPhase,
    /// The call carries camera video, so the camera can be turned on.
    pub can_film: bool,
    /// The call's connection, while it measures how it's doing, and how
    /// good it is.
    pub link: Option<Link>,
    pub link_quality: Quality,
    /// Media leaves end-to-end encrypted.
    pub end_to_end: bool,
    /// The soundboard's sounds this account may play in the call, in
    /// groups; none where the call has no soundboard, and empty while they
    /// load.
    pub soundboard: Option<Arc<[SoundGroup]>>,
}

/// A join sound the Discord account's settings give.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinSound {
    /// The server it plays in; none for every server without its own.
    pub server: Option<String>,
    pub sound: String,
    /// The sound's own server; none for Discord's own.
    pub guild: Option<String>,
}

/// A group of soundboard sounds: the account's favourites, a server's, or
/// Discord's own.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundGroup {
    pub name: String,
    pub sounds: Vec<SoundChoice>,
}

/// A soundboard sound, as the soundboard offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundChoice {
    pub id: String,
    pub name: String,
    /// Its Unicode emoji, or empty.
    pub emoji: String,
    /// Its custom emoji's picture.
    pub picture: Option<String>,
    /// Among the account's favourites.
    pub favorite: bool,
    /// The server it's from; none for Discord's own.
    pub guild: Option<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            stream_revision: 0,
            media: Default::default(),
            phase: Phase::Disconnected,
            room: None,
            name: String::new(),
            muted: true,
            deafened: false,
            muted_before_deafen: false,
            fake_deafen: false,
            participants: vec![],
            microphones: vec![],
            speakers: vec![],
            cameras: vec![],
            microphone: None,
            speaker: None,
            camera: None,
            error: None,
            error_id: 0,
            clip_notice: None,
            clip_notices: std::collections::VecDeque::new(),
            warning: None,
            sharing: None,
            watching: vec![],
            reconnecting_watches: vec![],
            watch_stats: std::collections::HashMap::new(),
            quality: StreamQuality::default(),
            camera_phase: CameraPhase::Off,
            can_film: false,
            link: None,
            link_quality: Quality::Unknown,
            end_to_end: false,
            soundboard: None,
        }
    }
}

fn next_clip_notice_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl State {
    pub fn report_error(&mut self, error: Option<String>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.error_id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.error = error;
    }

    pub fn report_clip_saved(&mut self, target: String, path: PathBuf, duration_ms: u64) {
        let notice = ClipNotice {
            id: next_clip_notice_id(),
            target,
            ok: true,
            path: Some(path),
            duration_ms,
            error: None,
        };
        if self.clip_notices.len() >= 8 {
            self.clip_notices.pop_front();
        }
        self.clip_notices.push_back(notice.clone());
        self.clip_notice = Some(notice);
    }

    pub fn report_clip_failed(&mut self, target: String, error: String) {
        let notice = ClipNotice {
            id: next_clip_notice_id(),
            target,
            ok: false,
            path: None,
            duration_ms: 0,
            error: Some(error),
        };
        if self.clip_notices.len() >= 8 {
            self.clip_notices.pop_front();
        }
        self.clip_notices.push_back(notice.clone());
        self.clip_notice = Some(notice);
    }

    pub fn active(&self) -> bool {
        self.phase != Phase::Disconnected
    }
    pub(crate) fn leaving(&mut self) {
        self.phase = Phase::Leaving;
        self.error = None;
    }

    fn disconnected(&mut self) {
        self.error = None;
        self.clip_notice = None;
        self.clip_notices.clear();
        self.phase = Phase::Disconnected;
        self.room = None;
        self.participants.clear();
        self.muted = true;
        self.deafened = false;
        self.muted_before_deafen = false;
        self.fake_deafen = false;
        self.warning = None;
        self.sharing = None;
        self.media = Default::default();
        self.watching.clear();
        self.reconnecting_watches.clear();
        self.watch_stats.clear();
        self.camera_phase = CameraPhase::Off;
        self.can_film = false;
        self.link = None;
        self.link_quality = Quality::Unknown;
        self.end_to_end = false;
        self.soundboard = None;
    }
}

#[derive(Clone, Debug)]
pub struct StreamRequest {
    pub room: String,
    pub account_generation: u64,
    revision: u64,
    watched: Vec<String>,
    pub user: String,
    pub replace: Option<String>,
}
impl StreamRequest {
    pub fn new(state: &State, account_generation: u64, user: String) -> Option<Self> {
        let request = Self {
            room: state.room.clone()?,
            account_generation,
            revision: state.stream_revision,
            watched: state.watching.iter().map(|w| w.user.clone()).collect(),
            user,
            replace: None,
        };
        request.current(state).then_some(request)
    }
    pub fn current(&self, state: &State) -> bool {
        state.phase == Phase::Connected
            && state.room.as_ref() == Some(&self.room)
            && self.revision == state.stream_revision
            && self
                .watched
                .iter()
                .eq(state.watching.iter().map(|w| &w.user))
            && !self.watched.contains(&self.user)
            && state
                .participants
                .iter()
                .any(|p| p.id == self.user && p.streaming && !p.local)
    }
    pub fn is_already_watched(&self, state: &State) -> bool {
        state.watching.iter().any(|w| w.user == self.user)
    }
    pub fn valid_for_add(&self, state: &State) -> bool {
        self.replace.is_none()
            && state.phase == Phase::Connected
            && state.room.as_ref() == Some(&self.room)
            && state.watching.len() < 4
            && !self.is_already_watched(state)
            && state
                .participants
                .iter()
                .any(|p| p.id == self.user && p.streaming && !p.local)
    }
    pub(crate) fn valid(&self, state: &State) -> bool {
        match &self.replace {
            Some(user) => {
                self.current(state) && self.watched.len() == 4 && self.watched.contains(user)
            }
            None => self.valid_for_add(state),
        }
    }
}

#[derive(Clone)]
pub enum Command {
    Media(u64, crate::media_fx::Action),
    Join(String),
    Leave,
    Mute(bool),
    Deafen(bool),
    /// Deafen immediately on join while remembering whether the mic should stay
    /// muted (`muted_before = true`) or unmute (`false`) once the user undeafens.
    DeafenOnJoin {
        muted_before: bool,
    },
    FakeDeafen(bool),
    /// Stop or resume uploading static Go Live stream preview thumbnails.
    HideStreamPreview(bool),
    /// Enable or disable 30s Stream Clips (Instant Replay) buffering.
    SetInstantReplay(bool),
    Devices,
    Microphone(String),
    Speaker(String),
    /// Film with the camera with this id from now on.
    Camera(String),
    /// Turn this account's camera on or off in the call.
    Video(bool),
    /// Share a screen or window with Discord's Go Live, at this quality,
    /// which is remembered for next time.
    GoLive(StreamQuality),
    /// Share the screen or window picked last in place of the one shared,
    /// keeping the stream; in a Wayland session, what the system's dialog picks.
    SwitchLive,
    StopLive,
    /// Play the soundboard sound with this id for everyone in the call.
    Soundboard(String),
    /// Play the soundboard sound with this id here only, to hear it first.
    PreviewSound(String),
    /// Add the soundboard sound with this id to the account's favourites,
    /// or take it out.
    FavoriteSound(String, bool),
    /// Watch the participant with this id's stream, replacing the currently focused stream.
    Watch(String),
    /// Add the participant with this id's stream to active streams without stopping existing ones.
    AddStream(StreamRequest),
    /// Stop watching someone's stream, or all streams if none is named.
    StopWatching(Option<String>),
    /// Focus on this stream for primary audio routing.
    FocusStream(Option<String>),
    /// Save the last ~30 seconds of a watched Go Live stream to `path`
    /// (container extension chosen to match the stream codec).
    SaveClip {
        user: String,
        path: PathBuf,
        at: std::time::Instant,
        session: u64,
        revision: u64,
    },
    /// Remove memberships this device left in voice channels, for example
    /// after Yapfast was killed. Ignored during a call.
    LeaveStale,
}

/// The networks whose voice channels can be joined, one call at a time.
pub(crate) struct Calls {
    /// The session lease holds the SDK store lock until native departure finishes.
    #[cfg(feature = "matrix")]
    pub session: SessionLease,
    /// The linked Discord account, which linking or unlinking changes while
    /// Yapfast runs.
    #[cfg(feature = "discord")]
    pub discord: watch::Receiver<Option<Discord>>,
    /// Active in-chat playback worker PID, mixed into outgoing Go Live audio.
    #[cfg(feature = "discord")]
    pub play_audio_pid: watch::Receiver<Option<u32>>,
}

pub struct Controller {
    commands: Option<mpsc::UnboundedSender<Command>>,
    pub states: watch::Receiver<State>,
    thread: Option<thread::JoinHandle<()>>,
    // What `restart` starts again with.
    #[cfg(feature = "matrix")]
    devices: Option<PathBuf>,
    #[cfg(all(feature = "matrix", feature = "discord"))]
    discord: watch::Receiver<Option<Discord>>,
    #[cfg(all(feature = "matrix", feature = "discord"))]
    play_audio_pid: watch::Receiver<Option<u32>>,
}

impl Controller {
    #[cfg(all(test, feature = "matrix"))]
    pub(crate) fn start(session: SessionLease) -> Result<Self> {
        let calls = Calls {
            session,
            #[cfg(feature = "discord")]
            discord: watch::channel(None).1,
            #[cfg(feature = "discord")]
            play_audio_pid: watch::channel(None).1,
        };
        Self::start_remembering(calls, None)
    }

    /// Starts with the devices chosen earlier on this machine, and saves each
    /// new choice to `devices`, a file that never leaves it.
    pub(crate) fn start_remembering(calls: Calls, devices: Option<PathBuf>) -> Result<Self> {
        #[cfg(all(feature = "matrix", feature = "discord"))]
        let discord = calls.discord.clone();
        #[cfg(all(feature = "matrix", feature = "discord"))]
        let play_audio_pid = calls.play_audio_pid.clone();
        #[cfg(feature = "matrix")]
        let remembered = devices.clone();
        let (commands, receiver) = mpsc::unbounded_channel();
        let mut initial = State::default();
        if let Some(path) = &devices {
            let chosen = Chosen::read(path);
            initial.microphone = chosen.microphone;
            initial.speaker = chosen.speaker;
            initial.camera = chosen.camera;
            initial.quality = chosen.quality;
        }
        let (states, snapshots) = watch::channel(initial.clone());
        let worker = thread::Builder::new()
            .name("yapfast-voice".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(
                        tokio::task::LocalSet::new()
                            .run_until(worker(calls, receiver, states, initial, devices)),
                    ),
                    Err(_) => {
                        states.send_modify(|state| {
                            state.error = Some(
                                crate::clock::tr(
                                    "Could not start voice. Restart Yapfast and try again.",
                                    "Не удалось запустить голосовой движок. Перезапустите Yapfast и попробуйте снова.",
                                )
                                .into(),
                            )
                        });
                    }
                }
            })
            .context("could not start voice worker")?;
        Ok(Self {
            commands: Some(commands),
            states: snapshots,
            thread: Some(worker),
            #[cfg(feature = "matrix")]
            devices: remembered,
            #[cfg(all(feature = "matrix", feature = "discord"))]
            discord,
            #[cfg(all(feature = "matrix", feature = "discord"))]
            play_audio_pid,
        })
    }

    /// Starts the worker again after `stop`, as after a failed sign-out.
    #[cfg(feature = "matrix")]
    pub(crate) fn restart(&mut self, session: SessionLease) {
        let calls = Calls {
            session,
            #[cfg(feature = "discord")]
            discord: self.discord.clone(),
            #[cfg(feature = "discord")]
            play_audio_pid: self.play_audio_pid.clone(),
        };
        if let Ok(controller) = Self::start_remembering(calls, self.devices.clone()) {
            *self = controller;
        }
    }

    pub fn command(&self, command: Command) -> bool {
        self.commands
            .as_ref()
            .is_some_and(|sender| sender.send(command).is_ok())
    }

    pub async fn stop(&mut self) {
        self.commands.take();
        if let Some(worker) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || worker.join()).await;
        }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.commands.take();
        // Shutdown is bounded by the join and departure deadlines. Keep the
        // process alive long enough to leave Matrix and release audio devices.
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

async fn worker(
    calls: Calls,
    mut commands: mpsc::UnboundedReceiver<Command>,
    snapshots: watch::Sender<State>,
    mut state: State,
    remembered: Option<PathBuf>,
) {
    while let Some(command) = commands.recv().await {
        match command {
            Command::Join(id) => {
                state.error = None;
                state.room = Some(id.clone());
                state.name.clear();
                state.phase = Phase::Joining;
                state.muted = true;
                state.deafened = false;
                state.fake_deafen = false;
                snapshots.send_replace(state.clone());
                let result = join(
                    &calls,
                    id,
                    &mut state,
                    &mut commands,
                    &snapshots,
                    remembered.as_deref(),
                )
                .await;
                state.disconnected();
                if let Err(error) = result {
                    state.report_error(Some(error.to_string()));
                }
                trim_after_call();
            }
            Command::Devices => match devices(&mut state) {
                Ok(()) => state.error = None,
                Err(error) => state.report_error(Some(error.to_string())),
            },
            Command::Microphone(id) => {
                state.microphone = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            Command::Speaker(id) => {
                state.speaker = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            Command::Camera(id) => {
                state.camera = Some(id);
                Chosen::write(remembered.as_deref(), &state);
            }
            Command::SetInstantReplay(enabled) => {
                #[cfg(feature = "discord")]
                crate::stream_worker::set_instant_replay(enabled);
                #[cfg(not(feature = "discord"))]
                let _ = enabled;
            }
            Command::SaveClip { user, .. } => {
                state.report_clip_failed(
                    user,
                    crate::clock::tr(
                        "No active stream to save a clip from.",
                        "Нет активного стрима для сохранения клипа.",
                    )
                    .into(),
                );
            }
            #[cfg(feature = "matrix")]
            Command::LeaveStale => crate::matrix_voice::leave_stale(&calls.session).await,
            _ => {}
        }
        snapshots.send_replace(state.clone());
    }
}

/// glibc keeps the heap a call freed for reuse, 17-20 MiB in a fake Discord
/// call with the microphone on, so Yapfast would stay at its size in the call.
/// Return it once the call has finished freeing it: its audio threads and
/// connections close on their own after it ends, and a Discord call had freed
/// everything 2 s after leaving. Turning a camera off frees its picture
/// buffers the same way.
pub(crate) fn trim_after_call() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    tokio::task::spawn_local(async {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim only returns unused allocator pages to the OS.
        unsafe { malloc_trim(0) };
    });
}

/// One call, from joining until leaving, on the network the channel is from.
#[allow(unused_variables)]
async fn join(
    calls: &Calls,
    id: String,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    snapshots: &watch::Sender<State>,
    remembered: Option<&Path>,
) -> Result<()> {
    #[cfg(feature = "discord")]
    if crate::network::Network::of(&id) == crate::network::Network::Discord {
        let discord = calls.discord.borrow().clone();
        return match (discord, crate::discord::parse_room(&id)) {
            (Some(discord), Some((guild, channel))) => {
                crate::discord_voice::call(
                    &discord,
                    guild,
                    channel,
                    state,
                    commands,
                    snapshots,
                    remembered,
                    Some(calls.play_audio_pid.clone()),
                )
                .await
            }
            _ => Err(anyhow::anyhow!(crate::clock::tr(
                "Discord isn't linked on this device.",
                "Discord не привязан на этом устройстве.",
            ))),
        };
    }
    #[cfg(feature = "matrix")]
    return crate::matrix_voice::call(&calls.session, id, state, commands, snapshots, remembered)
        .await;
    #[cfg(not(feature = "matrix"))]
    Err(anyhow::anyhow!(crate::clock::tr(
        "This build of Yapfast has no Matrix voice.",
        "В этой сборке Yapfast нет поддержки голоса Matrix.",
    )))
}

/// The file in Yapfast's data folder that remembers the chosen devices.
pub const DEVICES: &str = "devices.json";

/// The devices and stream quality chosen on this machine, kept beside its
/// other local files.
#[derive(Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct Chosen {
    microphone: Option<String>,
    speaker: Option<String>,
    #[serde(default)]
    camera: Option<String>,
    #[serde(default)]
    quality: StreamQuality,
}

impl Chosen {
    pub(crate) fn read(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(crate) fn write(path: Option<&Path>, state: &State) {
        let Some(path) = path else { return };
        let chosen = Self {
            microphone: state.microphone.clone(),
            speaker: state.speaker.clone(),
            camera: state.camera.clone(),
            quality: state.quality,
        };
        let result = serde_json::to_vec_pretty(&chosen)
            .map_err(std::io::Error::other)
            .and_then(|bytes| std::fs::write(path, bytes));
        if let Err(error) = result {
            tracing::warn!(%error, "could not remember the chosen devices and stream quality");
        }
    }
}

/// The system's microphones, speakers and cameras.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Devices {
    pub microphones: Vec<Device>,
    pub speakers: Vec<Device>,
    pub cameras: Vec<Device>,
}

/// The system's devices, listed without opening any of them.
pub fn list_devices() -> Result<Devices> {
    let mut state = State::default();
    devices(&mut state)?;
    Ok(Devices {
        microphones: state.microphones,
        speakers: state.speakers,
        cameras: state.cameras,
    })
}

pub(crate) fn devices(state: &mut State) -> Result<()> {
    state.cameras = crate::camera::list();
    let audio = audio()?;
    collect_devices(&audio, state);
    Ok(())
}

pub(crate) fn audio() -> Result<PlatformAudio> {
    crate::leveling::install();
    PlatformAudio::new().map_err(|_| {
        anyhow::anyhow!(crate::clock::tr(
            "Audio devices are unavailable. Check your system's audio service and permissions.",
            "Аудиоустройства недоступны. Проверьте аудиослужбу системы и разрешения.",
        ))
    })
}

pub(crate) fn collect_devices(audio: &PlatformAudio, state: &mut State) {
    state.microphones = audio
        .recording_devices()
        .map(|device| Device {
            id: device_id(device.id.as_str(), &device.name),
            name: device.name,
        })
        .collect();
    state.speakers = audio
        .playout_devices()
        .map(|device| Device {
            id: device_id(device.id.as_str(), &device.name),
            name: device.name,
        })
        .collect();
}

/// WebRTC's PulseAudio devices have no GUID, and LiveKit selects only by GUID,
/// which would always pick the first device. Those devices go by name instead,
/// as `name:` and the name WebRTC reports.
pub(crate) fn device_id(guid: &str, name: &str) -> String {
    if guid.is_empty() {
        format!("{NAMED}{name}")
    } else {
        guid.into()
    }
}

/// Marks a device id made from the device's name.
pub const NAMED: &str = "name:";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_notices_end_with_the_call_and_connection_failures_survive() {
        let mut state = State {
            phase: Phase::Connected,
            room: Some("first".into()),
            ..Default::default()
        };
        state.report_error(Some("Camera unavailable".into()));
        let old = state.error_id;
        state.fake_deafen = true;
        state.leaving();
        assert!(state.error.is_none());
        assert!(state.fake_deafen);
        state.disconnected();
        assert!(!state.active());
        assert!(!state.fake_deafen);
        assert!(state.error.is_none());

        state.report_error(Some("Lost the connection".into()));
        assert!(!state.active());
        assert_ne!(state.error_id, old);
        assert_eq!(state.error.as_deref(), Some("Lost the connection"));

        state.disconnected();
        state.phase = Phase::Connected;
        state.room = Some("second".into());
        state.report_error(Some("Camera unavailable".into()));
        assert_ne!(state.error_id, old);
        assert_eq!(state.error.as_deref(), Some("Camera unavailable"));
    }

    #[test]
    fn devices_without_a_guid_are_known_by_name_and_choices_stay_on_disk() {
        assert_eq!(device_id("", "Null Output"), "name:Null Output");
        assert_eq!(device_id("{0.0.1}", "Speakers"), "{0.0.1}");
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(DEVICES);
        assert!(Chosen::read(&path).microphone.is_none());
        let state = State {
            microphone: Some("name:USB Microphone".into()),
            speaker: Some("name:Null Output".into()),
            camera: Some("usb-0000:00:14.0-1".into()),
            quality: StreamQuality {
                resolution: Resolution::Source,
                fps: 60,
                high_quality: true,
            },
            ..Default::default()
        };
        Chosen::write(Some(&path), &state);
        let chosen = Chosen::read(&path);
        assert_eq!(chosen.microphone.as_deref(), Some("name:USB Microphone"));
        assert_eq!(chosen.speaker.as_deref(), Some("name:Null Output"));
        assert_eq!(chosen.camera.as_deref(), Some("usb-0000:00:14.0-1"));
        assert_eq!(chosen.quality, state.quality);
        // Choices saved before there was a quality to choose still load.
        std::fs::write(
            &path,
            br#"{"microphone": null, "speaker": "name:Null Output"}"#,
        )
        .unwrap();
        assert_eq!(Chosen::read(&path).quality, StreamQuality::default());
        std::fs::write(&path, b"not json").unwrap();
        assert!(Chosen::read(&path).speaker.is_none());
    }
}
