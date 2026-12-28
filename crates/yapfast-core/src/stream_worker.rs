//! Go Live runs in a worker process, `yapfast --stream-worker`, so screen
//! capture, video codecs and stream connections take memory only while
//! sharing or watching: the process exits when that stops and the memory
//! goes with it. Each worker shares this account's screen or shows one
//! other person's stream.
//!
//! Yapfast starts the worker with one [`Job`] as a JSON line on its standard
//! input, and reads [`Report`]s back from its standard output. Once Discord
//! has started the stream, a [`Control::Send`] line hands the worker the
//! stream's server, and it sends the video there; a [`Control::Switch`] line
//! shares another screen, window or camera on the same stream. A `stop` line, or
//! closing its input, ends the job. Frames go to the UI through [`crate::frames`].

use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as channel,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use yapfast_discord::{
    congestion,
    rtp::Codec,
    stream::StreamServer,
    stream_connection::{self, Link, ReceivedSound, StreamReceiver, StreamSender},
};

use livekit::webrtc::{
    native::yuv_helper,
    video_frame::{I420Buffer, VideoBuffer},
};

use crate::{
    decode::Decoder,
    encode::{self, Effort, Encoder},
    frames::{Frames, Writer},
    stream_audio,
    voice::{Resolution, StreamQuality, StreamStats},
};

mod effects;
#[cfg(all(windows, hwenc))]
mod windows_capture;
use crate::media_fx::VideoFx;

#[cfg(windows)]
struct DesktopApartment {
    uninitialize: bool,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(windows)]
impl DesktopApartment {
    fn open() -> Result<Self> {
        use windows::Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
        };
        // SAFETY: the reserved parameter is null. This guard stays on this thread
        // and balances each successful call, including S_FALSE.
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if status != RPC_E_CHANGED_MODE {
            status.ok()?;
        }
        Ok(Self {
            uninitialize: status.is_ok(),
            _thread_bound: std::marker::PhantomData,
        })
    }
}

#[cfg(windows)]
impl Drop for DesktopApartment {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: this thread successfully initialized a COM apartment.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// The argument that starts Yapfast as a stream worker.
pub const ARGUMENT: &str = "--stream-worker";

/// The largest frame shared at 1080p. Discord's own client trials 1080p at
/// 30 fps for accounts without Nitro, up to 5 Mbit/s (its "frontier tuning"
/// experiment); larger screens are scaled down to it.
pub const SHARE_WIDTH: u32 = 1920;
pub const SHARE_HEIGHT: u32 = 1080;
/// The largest preview of the shared screen the UI shows.
pub const PREVIEW_WIDTH: u32 = 1280;
pub const PREVIEW_HEIGHT: u32 = 720;
/// The largest picture shown of someone else's stream; larger ones are
/// scaled down to it. Up to 4K (3840x2160) fits directly without CPU scaling.
pub const WATCH_WIDTH: u32 = 3840;
pub const WATCH_HEIGHT: u32 = 2160;
/// Standalone chat video attachment playback bounds (RGBA shared frames).
pub(crate) const PLAY_WIDTH: u32 = 2560;
pub(crate) const PLAY_HEIGHT: u32 = 1440;
/// The largest preview Discord shows of a stream, and how often Yapfast
/// refreshes it while streaming (with adaptive 429 backoff in `discord_voice`).
const THUMBNAIL_WIDTH: u32 = 512;
const THUMBNAIL_HEIGHT: u32 = 288;
const THUMBNAIL_EVERY: Duration = Duration::from_secs(60);
/// How long a shared stream whose connection ended waits for a server
/// Discord moved it to.
const MOVE_GRACE: Duration = Duration::from_secs(5);
/// How often a shared screen reports how it goes out, for the call's details.
const SENDING_EVERY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Job {
    /// Captures `source`, writing frames that fit `width` by `height` to the
    /// frames file at `frames`.
    Share {
        source: Source,
        #[serde(default)]
        effects: VideoFx,
        frames: PathBuf,
        width: u32,
        height: u32,
        fps: u32,
        /// How hard the encoder works on each frame.
        #[serde(default)]
        effort: Effort,
        /// Encoding on the GPU's encoder, where it has one.
        #[serde(default)]
        hardware: bool,
        /// Sibling `Worker::play` process id whose audio is captured into the stream.
        #[serde(default)]
        include_audio_pid: Option<u32>,
        /// Publish the local preview at up to the shared stream's resolution.
        #[serde(default)]
        enhanced_preview: bool,
        /// Suppress generating and uploading static Go Live preview thumbnails.
        #[serde(default)]
        hide_preview: bool,
        /// Buffer the last ~30 seconds of compressed video/audio for Stream Clips.
        #[serde(default)]
        replay_enabled: bool,
        /// Effective parent network settings applied before opening sockets.
        #[serde(default)]
        network: yapfast_discord::connectivity::WorkerNetworkConfig,
    },
    /// Receives and decodes the stream at `server`, writing pictures that
    /// fit `width` by `height` to the frames file at `frames`.
    Watch {
        server: StreamServer,
        frames: PathBuf,
        width: u32,
        height: u32,
        /// Where the stream's sound plays: the call's speakers, or the
        /// default output.
        #[serde(default)]
        speakers: Option<String>,
        /// Deafened in the call, so the stream's sound stays quiet.
        #[serde(default)]
        deafened: bool,
        /// How loud its sound plays; see [`crate::volume`].
        #[serde(default = "as_it_comes")]
        volume: f32,
        /// Whether Discord currently reports this watched stream as paused.
        #[serde(default)]
        paused: bool,
        /// Buffer the last ~30 seconds of compressed video/audio for Stream Clips.
        #[serde(default)]
        replay_enabled: bool,
        /// Effective parent network settings applied before opening sockets.
        #[serde(default)]
        network: yapfast_discord::connectivity::WorkerNetworkConfig,
    },
    /// Plays the video file at `file`, which may still be downloading,
    /// writing pictures that fit `width` by `height` to the frames file at
    /// `frames`; see [`crate::video_player`].
    Play {
        file: PathBuf,
        /// Its size, when known before it's downloaded.
        size: Option<u64>,
        frames: PathBuf,
        width: u32,
        height: u32,
        speakers: Option<String>,
        volume: f32,
    },
    /// Takes a picture of each screen in `screens`, by the ids [`shareable`]
    /// listed them with, scaled down to fit `width` by `height`, for the
    /// share menu to show. Each comes as a [`Report::Screen`].
    Glance {
        screens: Vec<u64>,
        width: u32,
        height: u32,
    },
}

impl Job {
    /// What the job is, for the log.
    fn kind(&self) -> &'static str {
        match self {
            Self::Share { .. } => "share",
            Self::Watch { .. } => "watch",
            Self::Play { .. } => "play",
            Self::Glance { .. } => "glance",
        }
    }

    /// The size its pictures fit in.
    fn bounds(&self) -> (u32, u32) {
        match *self {
            Self::Share { width, height, .. }
            | Self::Watch { width, height, .. }
            | Self::Play { width, height, .. }
            | Self::Glance { width, height, .. } => (width, height),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A screen or window the person picks in the system's dialog, or what
    /// they picked from [`shareable`] where there's none.
    Screen,
    /// A screen by the id [`shareable`] listed it with.
    Display(u64),
    /// A window by the id [`shareable`] listed it with.
    Window(u64),
    /// A camera by its id in [`crate::camera::list`], such as OBS's virtual
    /// camera.
    Camera(String),
    /// Moving colour bars, for testing without a screen to capture.
    TestPattern,
}

/// Whether the system's dialog, the screen sharing portal, picks the screen or
/// window to share, rather than Yapfast listing them: in a Wayland session.
/// libwebrtc captures through the portal only there, and through X11 in any
/// other Linux session, as it decides by the same variables; its X11
/// capturers list what there is, as Windows' do. XFCE, for one, has no
/// screen sharing portal on X11.
pub fn portal_picks() -> bool {
    cfg!(target_os = "linux")
        && wayland_session(
            std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
        )
}

/// Whether a session of this `kind`, in `XDG_SESSION_TYPE`, with a Wayland
/// display named or not, is one libwebrtc captures through the portal in.
fn wayland_session(kind: Option<&str>, wayland_display: bool) -> bool {
    kind.is_some_and(|kind| kind.starts_with("wayland")) && wayland_display
}

/// A screen, window or camera [`shareable`] lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shareable {
    pub source: Source,
    pub title: String,
}

/// What Yapfast can share: the screens, then the windows, unless
/// [`portal_picks`], then the cameras. On Windows, Yapfast's own windows
/// aren't among them, nor its console's.
pub fn shareable() -> Vec<Shareable> {
    let mut listed = screens_and_windows();
    listed.extend(crate::camera::list().into_iter().map(|device| Shareable {
        source: Source::Camera(device.id),
        title: device.name,
    }));
    listed
}

fn screens_and_windows() -> Vec<Shareable> {
    if portal_picks() {
        return Vec::new();
    }
    use livekit::webrtc::desktop_capturer::DesktopCaptureSourceType;
    let screens = sources(DesktopCaptureSourceType::Screen);
    let count = screens.len();
    let screens = screens
        .into_iter()
        .enumerate()
        .map(|(index, screen)| Shareable {
            source: Source::Display(screen.id()),
            title: if count == 1 {
                "Entire screen".to_owned()
            } else {
                format!("Screen {}", index + 1)
            },
        });
    // The console belongs to its host, so libwebrtc lists it as another
    // application's window.
    #[cfg(windows)]
    // SAFETY: no arguments; it only reads this process's console.
    let console = unsafe { windows::Win32::System::Console::GetConsoleWindow() }.0 as u64;
    #[cfg(not(windows))]
    let console = 0;
    let windows = sources(DesktopCaptureSourceType::Window)
        .into_iter()
        .filter_map(|window| {
            let title = window.title();
            (!title.trim().is_empty() && window.id() != console).then(|| Shareable {
                source: Source::Window(window.id()),
                title,
            })
        });
    screens.chain(windows).collect()
}

fn sources(
    kind: livekit::webrtc::desktop_capturer::DesktopCaptureSourceType,
) -> Vec<livekit::webrtc::desktop_capturer::CaptureSource> {
    #[cfg(windows)]
    let _com = DesktopApartment::open().ok();
    livekit::webrtc::desktop_capturer::DesktopCapturer::new(
        livekit::webrtc::desktop_capturer::DesktopCapturerOptions::new(kind),
    )
    .map(|capturer| capturer.get_source_list())
    .unwrap_or_default()
}

/// What [`Source::Screen`] shares: the pick from [`shareable`] in the share
/// menu, until another. Where [`portal_picks`], the pick may be
/// [`Source::Screen`] itself, which the system's dialog picks.
static PICKED: Mutex<Source> = Mutex::new(Source::Screen);

/// Shares `source` from now on where [`Source::Screen`] is asked for.
pub fn pick(source: Source) {
    *PICKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = source;
}

/// `source`, with [`Source::Screen`] as what was picked.
fn picked(source: Source) -> Source {
    match source {
        Source::Screen => PICKED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone(),
        source => source,
    }
}

/// What Yapfast tells a running job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Conversation {
        path: PathBuf,
        audio: crate::conversation::Transfer,
    },
    Effects(VideoFx),
    /// Send the video to the server Discord started the stream on.
    Send(StreamServer),
    /// Updates the worker's effective Discord network settings before opening sockets.
    Network(yapfast_discord::connectivity::WorkerNetworkConfig),
    /// Share this screen or window in place of the one shared, once it gives
    /// a picture; where [`portal_picks`], what the system's dialog picks. The
    /// stream goes on with the one shared until then, and when the dialog is
    /// cancelled.
    Switch(Source),
    /// Updates which sibling `Worker::play` process's audio joins the stream.
    IncludeAudioPid(Option<u32>),
    /// Suppress or resume generating static preview thumbnails while sharing.
    HidePreview(bool),
    /// Enable or disable 30s Stream Clips replay buffering in a running share/watch worker.
    ReplayEnabled(bool),
    ReplaySound(bool),
    /// Play a watched stream's sound, or not, as being deafened changes.
    Hear(bool),
    /// Play a watched stream's or a video's sound this loud.
    Volume(f32),
    /// Tells a watching worker whether Discord marks the watched stream as paused.
    StreamPaused(bool),
    /// Saves the last ~30 seconds of compressed video/audio from a watched
    /// stream to `path` (extension matched to the stream's codec).
    SaveClip {
        path: PathBuf,
    },
    /// Play the video, from the start once it has ended.
    Play,
    Pause,
    /// Move to this many milliseconds into the video.
    Seek(u64),
    /// Draw the video's pictures to fit this.
    Size {
        width: u32,
        height: u32,
    },
    /// These bytes of the video's file arrived, `from` up to `to`; `size`
    /// is the whole file's, once known.
    Arrived {
        from: u64,
        to: u64,
        size: Option<u64>,
    },
    /// The video's file finished downloading, with this size; none when the
    /// download failed.
    Downloaded {
        size: Option<u64>,
    },
}

fn as_it_comes() -> f32 {
    1.0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Report {
    /// The worker opened the frames file.
    Ready,
    /// Frames are flowing, at this size after scaling.
    Sharing { width: u32, height: u32 },
    /// Sharing: the video reaches the stream server. Watching: the first
    /// picture is on screen.
    Streaming,
    /// Sharing: the transport is recovering while capture keeps running.
    ShareReconnecting,
    /// Sharing: capture is still running and needs another stream server.
    ReconnectShare { reason: String },
    /// Watching: the transport is recovering on the current stream server.
    WatchReconnecting,
    /// Watching: the connection or video decoder stalled and needs a fresh watch session.
    ReconnectWatch { reason: String },
    /// Sharing: how the stream goes out, once a second while it's live.
    Sending(StreamStats),
    /// Watching: decoded viewer diagnostics, once a second while pictures flow.
    Watching(crate::voice::WatchStats),
    /// Watching: an Instant Replay clip finished remuxing to disk.
    ClipSaved { path: PathBuf, duration_ms: u64 },
    /// Watching: an Instant Replay clip save failed.
    ClipFailed { error: String },
    /// Sharing: a preview of the stream for Discord to show, a JPEG as a
    /// data URI. The first comes once a picture isn't black, then one every
    /// 5 minutes, as Discord's client sends them.
    Preview { thumbnail: String },
    /// The video file opened: how long it plays, when it says, its
    /// pictures' size, and whether its sound plays.
    Opened {
        duration_ms: Option<u64>,
        width: u32,
        height: u32,
        sound: bool,
    },
    /// The video waits for this byte of its file, which hasn't arrived.
    Needs { at: u64 },
    /// The video played to its end, and waits there.
    Finished,
    /// A picture of the screen [`shareable`] listed by `id`, for
    /// [`Job::Glance`]: RGBA pixels, `width` by `height`.
    Screen {
        id: u64,
        width: u32,
        height: u32,
        #[serde(with = "base64_pixels")]
        rgba: Vec<u8>,
    },
    /// Anonymized connectivity/media status update from the child worker.
    NetworkStatus(yapfast_discord::connectivity::WorkerConnectivityUpdate),
    /// The job ended: without an error when it was told to stop.
    Ended { error: Option<String> },
}

/// Runs this process as a stream worker until its job ends.
pub fn run() -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // SAFETY: this sets the worker's DPI policy before capture creates any
        // windows. It may already be set by the executable manifest.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }
    // The stream connection uses TLS; nothing else here has started it.
    let _ = crate::init_tls();
    let output = Arc::new(Mutex::new(std::io::stdout()));
    let net_output = output.clone();
    yapfast_discord::connectivity::set_worker_reporter(Some(Arc::new(move |update| {
        if let Ok(line) = serde_json::to_string(&Report::NetworkStatus(update)) {
            let mut out = net_output
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    })));
    serve(Box::new(BufReader::new(std::io::stdin())), &mut |report| {
        // Yapfast is gone if this fails; the job ends when its input closes.
        let mut out = output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string(&report).unwrap_or_default()
        );
        let _ = out.flush();
    });
    yapfast_discord::connectivity::set_worker_reporter(None);
    yapfast_discord::net::shutdown_connectivity();
    Ok(())
}

fn serve(mut input: Box<dyn BufRead + Send>, report: &mut dyn FnMut(Report)) {
    let mut line = String::new();
    let job = match input.read_line(&mut line) {
        Ok(_) => {
            serde_json::from_str::<Job>(&line).map_err(|error| anyhow!("unknown job: {error}"))
        }
        Err(error) => Err(error.into()),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stopper = stop.clone();
    let (controls, received) = channel::channel();
    // Reading stdin blocks, so a thread waits for controls, the stop line or the end.
    std::thread::spawn(move || {
        for line in input.lines() {
            let Ok(line) = line else { break };
            if line.trim() == "stop" {
                break;
            }
            match serde_json::from_str::<Control>(&line) {
                Ok(control) => {
                    let _ = controls.send(control);
                }
                Err(error) => tracing::warn!(%error, "unknown stream worker control"),
            }
        }
        stopper.store(true, Ordering::Relaxed);
    });
    let result = job.and_then(|job| match job {
        Job::Share {
            source,
            effects,
            frames,
            width,
            height,
            fps,
            effort,
            hardware,
            include_audio_pid,
            enhanced_preview,
            hide_preview,
            replay_enabled,
            network,
        } => {
            yapfast_discord::net::apply_worker_config(network);
            let _high_res_timer = crate::timer::HighResTimerGuard::acquire();
            let fps = fps.clamp(1, 60);
            let preview_bounds = if enhanced_preview {
                (width, height)
            } else {
                (PREVIEW_WIDTH, PREVIEW_HEIGHT)
            };
            let sink = Sink {
                writer: Writer::open(&frames)?,
                controls: received,
                server: None,
                sound: source != Source::TestPattern,
                include_audio_pid,
                video: None,
                filter: effects::Filter::new(fps, effects),
                fps: effects.rate(fps),
                effort,
                hardware,
                preview_bounds,
                started: Instant::now(),
                streaming: false,
                hide_preview,
                preview_due: None,
                last_local_preview: None,
                thumbnail: None,
                lost: None,
                rgba_scratch: Vec::new(),
                thumbnail_rx: None,
                replay: ReplayRecorder::new(replay_enabled),
            };
            report(Report::Ready);
            match source {
                Source::TestPattern => test_pattern(sink, width, height, &stop, report),
                source => capture_screen(source, sink, width, height, &stop, report),
            }
        }
        Job::Watch {
            server,
            frames,
            width,
            height,
            speakers,
            deafened,
            volume,
            paused,
            replay_enabled,
            network,
        } => {
            yapfast_discord::net::apply_worker_config(network);
            let _high_res_timer = crate::timer::HighResTimerGuard::acquire();
            let writer = Writer::open(&frames)?;
            report(Report::Ready);
            let hearing = Arc::new(AtomicBool::new(!deafened));
            let sound = Sound {
                speakers,
                hearing,
                volume: Arc::new(stream_audio::Volume::new(volume)),
                controls: received,
            };
            watch(
                server,
                writer,
                (width, height),
                sound,
                paused,
                replay_enabled,
                &stop,
                report,
            )
        }
        Job::Play {
            file,
            size,
            frames,
            width,
            height,
            speakers,
            volume,
        } => {
            let _high_res_timer = crate::timer::HighResTimerGuard::acquire();
            let writer = Writer::open(&frames)?;
            report(Report::Ready);
            let job = crate::video_player::Playing {
                path: file,
                size,
                width,
                height,
                sound: true,
                speakers,
                volume,
            };
            crate::video_player::play(job, writer, received, &stop, report)
        }
        Job::Glance {
            screens,
            width,
            height,
        } => {
            report(Report::Ready);
            glance(&screens, width, height, &stop, report);
            Ok(())
        }
    });
    report(Report::Ended {
        error: result.err().map(|error| format!("{error:#}")),
    });
}

/// Where each frame goes: the UI's preview, then Discord once the stream
/// has a server.
struct Sink {
    filter: effects::Filter,
    writer: Writer,
    controls: channel::Receiver<Control>,
    /// The server to send to from the next frame, which gives the stream its size.
    server: Option<StreamServer>,
    /// Whether to share other applications' sound too: not for the test
    /// pattern.
    sound: bool,
    include_audio_pid: Option<u32>,
    video: Option<Video>,
    fps: u32,
    effort: Effort,
    hardware: bool,
    preview_bounds: (u32, u32),
    started: Instant,
    streaming: bool,
    /// Privacy setting: do not generate or report stream preview thumbnails.
    hide_preview: bool,
    /// When the stream's next preview is due: from when it starts.
    preview_due: Option<Instant>,
    last_local_preview: Option<Instant>,
    /// A preview made but not reported yet.
    thumbnail: Option<String>,
    /// In-flight background JPEG + base64 encoder result.
    thumbnail_rx: Option<std::sync::mpsc::Receiver<Result<String>>>,
    /// When the stream connection ended, while Discord may still name a
    /// server it moved the stream to.
    lost: Option<Instant>,
    rgba_scratch: Vec<u8>,
    replay: ReplayRecorder,
}

struct Video {
    sender: StreamSender,
    encoder: Encoder,
    #[cfg(all(windows, hwenc))]
    gpu: Option<Arc<windows_capture::Gpu>>,
    /// Other applications' and internal player's sound, while sharing a screen.
    sound: Option<stream_audio::Capture>,
    /// Retained across `Ok(None)` (AMF `EAGAIN`) or non-keyframe encoder outputs
    /// until an actual IDR keyframe is emitted.
    pending_keyframe: bool,
    /// When the stream last reported how it goes out, and the bytes it had
    /// sent then.
    measured: (Instant, u64),
}

fn begin_pending_keyframe(pending: &mut bool, requested: bool, recreated: bool) -> bool {
    *pending |= requested || recreated;
    *pending
}

fn finish_pending_keyframe(pending: &mut bool, emitted_keyframe: Option<bool>) {
    if emitted_keyframe == Some(true) {
        *pending = false;
    }
}

impl Video {
    /// How the stream goes out, with the kbit/s sent since it last said.
    fn sending(&mut self, fps: u32) -> StreamStats {
        let sent = self.sender.sent();
        let (since, before) = self.measured;
        let bits = sent.video_bytes.saturating_sub(before) * 8;
        let milliseconds = since.elapsed().as_millis().max(1) as u64;
        self.measured = (Instant::now(), sent.video_bytes);
        let (width, height) = self.encoder.size();
        StreamStats {
            engine: self.encoder.engine().to_owned(),
            codec: self.encoder.codec().name().to_owned(),
            width,
            height,
            fps,
            target_kbps: self.encoder.bitrate(),
            sent_kbps: (bits / milliseconds) as u32,
            keyframe_requests: sent.keyframe_requests,
            resent: sent.resent,
        }
    }
}

/// The codecs only a GPU encodes, most wanted first, offered before H264
/// where the GPU's encoder for them opens.
const GPU_CODECS: [Codec; 2] = [Codec::Av1, Codec::H265];

fn log_encoder(encoder: &Encoder) {
    let (width, height) = encoder.size();
    tracing::info!(
        engine = encoder.engine(),
        codec = ?encoder.codec(),
        width,
        height,
        "encoding the stream"
    );
}

static CAPTURE_PROFILE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var_os("YAPFAST_CAPTURE_PROFILE").as_deref() == Some(std::ffi::OsStr::new("1"))
});

#[derive(Clone, Copy)]
enum Input<'a> {
    I420(&'a I420Buffer),
    #[cfg(all(windows, hwenc))]
    D3d11(
        &'a windows_capture::Captured,
        &'a windows_capture::Processor,
        (u32, u32),
    ),
}

impl<'a> Input<'a> {
    fn size(self) -> (u32, u32) {
        match self {
            Self::I420(picture) => (picture.width(), picture.height()),
            #[cfg(all(windows, hwenc))]
            Self::D3d11(_, _, size) => size,
        }
    }

    #[cfg(all(windows, hwenc))]
    fn gpu(self) -> Option<&'a Arc<windows_capture::Gpu>> {
        match self {
            Self::I420(_) => None,
            Self::D3d11(frame, ..) => Some(&frame.gpu),
        }
    }
}

impl Sink {
    #[cfg(all(windows, hwenc))]
    fn fallback_to_cpu(&mut self) {
        self.hardware = false;
        if let Some(video) = self.video.as_mut() {
            for codec in GPU_CODECS {
                video.sender.withdraw(codec);
            }
        }
    }

    fn write_preview(&mut self, picture: &I420Buffer) {
        if self.writer.preview_ready(self.last_local_preview) && self.writer.begin_preview_frame() {
            self.last_local_preview = Some(Instant::now());
            let (width, height) = fit(
                picture.width(),
                picture.height(),
                self.preview_bounds.0,
                self.preview_bounds.1,
            );
            if let Err(error) =
                self.writer
                    .write_video(as_i420(picture), width, height, &mut self.rgba_scratch)
            {
                tracing::warn!(%error, width, height, "could not write local share preview frame");
            }
        }
    }

    /// Takes a frame at the size it's sent: the preview shows it, scaled
    /// down to fit, and Discord gets it once the stream has a server.
    fn frame(&mut self, picture: &I420Buffer) -> Result<()> {
        self.filter.dirty = false;
        let size = (picture.width(), picture.height());
        if self.filter.prefs.pixel_effects() || self.filter.size(size.0, size.1) != size {
            let output = self.filter.run(picture);
            let result = self.publish(&output);
            self.filter.output = Some(output);
            result
        } else {
            self.publish(picture)
        }
    }

    fn publish(&mut self, picture: &I420Buffer) -> Result<()> {
        self.write_preview(picture);
        self.write_thumbnail(picture);
        self.submit(Input::I420(picture))
    }

    fn poll_thumbnail(&mut self) {
        let Some(rx) = self.thumbnail_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(thumbnail)) => {
                self.thumbnail_rx = None;
                if !self.hide_preview {
                    self.thumbnail = Some(thumbnail);
                }
            }
            Ok(Err(error)) => {
                self.thumbnail_rx = None;
                tracing::warn!(error = format!("{error:#}"), "could not make a preview");
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.thumbnail_rx = None;
            }
        }
    }

    fn write_thumbnail(&mut self, picture: &I420Buffer) {
        if self.hide_preview {
            self.preview_due = None;
            self.thumbnail = None;
            self.thumbnail_rx = None;
            return;
        }
        self.poll_thumbnail();
        if self.preview_due.is_some_and(|due| due <= Instant::now())
            && self.thumbnail_rx.is_none()
            && !is_black(picture)
        {
            let (width, height, rgba) = thumbnail_rgba(picture, &mut self.rgba_scratch);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            match std::thread::Builder::new()
                .name("yapfast-thumbnail".into())
                .spawn(move || {
                    let _ = tx.send(encode_thumbnail_jpeg(width, height, rgba));
                }) {
                Ok(_) => self.thumbnail_rx = Some(rx),
                Err(error) => {
                    tracing::warn!(%error, "could not spawn thumbnail encoder thread");
                }
            }
            self.preview_due = Some(Instant::now() + THUMBNAIL_EVERY);
        }
    }

    fn submit(&mut self, input: Input<'_>) -> Result<()> {
        let (width, height) = input.size();
        if self.server.is_some() {
            let (offers, encoder) = self.offers(input)?;
            let server = self.server.take().expect("checked above");
            self.video = None;
            self.streaming = false;
            self.lost = None;
            let sender = StreamSender::start(server, width, height, self.fps, offers)?;
            let sound = if self.sound {
                stream_audio::Capture::start_with_tap(
                    sender.sound(),
                    self.include_audio_pid,
                    Some(self.replay.outgoing_audio_tap()),
                )
                .inspect_err(|error| {
                    tracing::warn!(error = format!("{error:#}"), "sharing without sound")
                })
                .ok()
            } else {
                None
            };
            self.video = Some(Video {
                sender,
                encoder,
                #[cfg(all(windows, hwenc))]
                gpu: input.gpu().cloned(),
                sound,
                pending_keyframe: true,
                measured: (Instant::now(), 0),
            });
        }
        let Some(video) = self.video.as_ref() else {
            return Ok(());
        };
        // Discord's choice of codec changes as viewers come and go.
        let codec = video.sender.codec().unwrap_or(video.encoder.codec());
        let resized = video.encoder.size() != (width, height);
        #[cfg(all(windows, hwenc))]
        let changed_input = match (video.gpu.as_ref(), input.gpu()) {
            (Some(before), Some(now)) => !Arc::ptr_eq(before, now),
            (None, None) => false,
            _ => true,
        };
        #[cfg(not(all(windows, hwenc)))]
        let changed_input = false;
        let encoder_recreated = std::mem::take(&mut self.filter.reconfigure)
            || resized
            || changed_input
            || codec != video.encoder.codec();
        if encoder_recreated {
            let opened = self.encoder(codec, input);
            let video = self.video.as_mut().expect("checked above");
            match opened {
                Ok(encoder) => {
                    video.encoder = encoder;
                    #[cfg(all(windows, hwenc))]
                    {
                        video.gpu = input.gpu().cloned();
                    }
                    if resized {
                        video.sender.resize(width, height);
                    }
                }
                // A GPU codec that opened at the start may not open again,
                // or at another size: Discord then chooses another, which
                // the next frame opens.
                Err(error) if codec != stream_connection::SEND_CODEC => {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        ?codec,
                        "the GPU's encoder didn't open again"
                    );
                    video.sender.withdraw(codec);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
        let Some(video) = self.video.as_mut() else {
            return Ok(());
        };
        let wanted = (video.sender.target() / 1000) as u32;
        let aimed = video.encoder.bitrate();
        // Not on every wobble, which would churn the rate control.
        if wanted.abs_diff(aimed) > aimed / 10 {
            match video.encoder.set_bitrate(wanted) {
                Ok(()) => tracing::debug!(kbps = wanted, "the encoder follows the stream's target"),
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "could not change the bitrate")
                }
            }
        }
        let pts = self.started.elapsed().as_micros() as u64 * encode::CLOCK / 1_000_000;
        let replay_keyframe =
            self.replay.poll_keyframe_action(Instant::now()) != ReplayKeyframeAction::None;
        let keyframe = begin_pending_keyframe(
            &mut video.pending_keyframe,
            video.sender.take_keyframe_request() || replay_keyframe,
            encoder_recreated,
        );
        let codec = video.encoder.codec();
        let (enc_width, enc_height) = video.encoder.size();
        let encode_started = (*CAPTURE_PROFILE).then(Instant::now);
        let encoded = match input {
            Input::I420(picture) => video.encoder.encode_i420(picture, pts, keyframe),
            #[cfg(all(windows, hwenc))]
            Input::D3d11(frame, processor, _) => {
                video.encoder.encode_d3d11(keyframe, |target, slice| {
                    let started = (*CAPTURE_PROFILE).then(Instant::now);
                    let result = processor.render(&frame.surface, target, slice);
                    if let Some(started) = started {
                        eprintln!(
                            "go-live profile stage=gpu_convert_scale us={}",
                            started.elapsed().as_micros()
                        );
                    }
                    result
                })
            }
        };
        if let Some(started) = encode_started {
            eprintln!(
                "go-live profile stage=encode us={} produced={}",
                started.elapsed().as_micros(),
                matches!(&encoded, Ok(Some(_)))
            );
        }
        match encoded {
            Ok(Some(frame)) => {
                finish_pending_keyframe(&mut video.pending_keyframe, Some(frame.keyframe));
                self.replay.push_video(
                    codec,
                    enc_width,
                    enc_height,
                    frame.keyframe,
                    Instant::now(),
                    pts as u32,
                    frame.data,
                );
                video.sender.send(stream_connection::Frame {
                    data: frame.data.to_vec(),
                    codec,
                    timestamp: pts as u32,
                    keyframe: frame.keyframe,
                });
            }
            Ok(None) => {
                finish_pending_keyframe(&mut video.pending_keyframe, None);
            }
            // Only the GPU encodes AV1 and H265: Discord chooses another
            // codec instead, which the next frame encodes.
            Err(error) if codec != stream_connection::SEND_CODEC => {
                video.pending_keyframe = true;
                tracing::warn!(
                    error = format!("{error:#}"),
                    ?codec,
                    "the GPU's encoder failed"
                );
                video.sender.withdraw(codec);
            }
            Err(error) => {
                video.pending_keyframe = true;
                return Err(error);
            }
        }
        Ok(())
    }

    /// The codecs to offer Discord, most wanted first, and an encoder for
    /// the first: AV1, then H265, where the GPU's encoder for each opens,
    /// then H264. Discord streams the first every viewer decodes. Each is
    /// opened to see that it opens, and only the first kept.
    fn offers(&self, input: Input<'_>) -> Result<(Vec<Codec>, Encoder)> {
        let mut offers = vec![];
        let mut first = None;
        for codec in GPU_CODECS.iter().copied().filter(|_| self.hardware) {
            if let Ok(encoder) = self.open(codec, input) {
                offers.push(codec);
                first.get_or_insert(encoder);
            }
        }
        offers.push(stream_connection::SEND_CODEC);
        let encoder = match first {
            Some(encoder) => encoder,
            None => self.open(stream_connection::SEND_CODEC, input)?,
        };
        log_encoder(&encoder);
        Ok((offers, encoder))
    }

    /// An encoder for the stream in `codec`, as [`Self::open`] opens it.
    fn encoder(&self, codec: Codec, input: Input<'_>) -> Result<Encoder> {
        let encoder = self.open(codec, input)?;
        log_encoder(&encoder);
        Ok(encoder)
    }

    /// An encoder in `codec`, at the stream's target, or what a stream of
    /// `height` lines starts at before it has one.
    fn open(&self, codec: Codec, input: Input<'_>) -> Result<Encoder> {
        let (width, height) = input.size();
        let target = self.video.as_ref().map_or_else(
            || congestion::start(stream_connection::max_bitrate(height).into()),
            |video| video.sender.target(),
        );
        #[cfg(all(windows, hwenc))]
        if let Some(gpu) = input.gpu() {
            return Encoder::new_d3d11(
                codec,
                (width, height),
                self.fps,
                (target / 1000) as u32,
                self.effort,
                &gpu.device,
                &gpu.context,
                gpu.vendor,
            );
        }
        Encoder::new(
            codec,
            width,
            height,
            self.fps,
            (target / 1000) as u32,
            self.effort,
            self.hardware,
        )
    }

    fn lost_link(&mut self, reason: String, report: &mut dyn FnMut(Report)) {
        let expired = reason.contains("4006") || reason.contains("4009");
        let lost = *self.lost.get_or_insert_with(Instant::now);
        if expired || lost.elapsed() >= MOVE_GRACE {
            self.video = None;
            self.streaming = false;
            self.preview_due = None;
            self.lost = None;
            report(Report::ReconnectShare { reason });
        }
    }

    /// Reports connection changes without stopping capture, and returns a requested new source.
    fn check(&mut self, report: &mut dyn FnMut(Report)) -> Result<Option<Source>> {
        self.replay.drain_reports(report);
        let mut switch = None;
        while let Ok(control) = self.controls.try_recv() {
            match control {
                Control::Send(server) => self.server = Some(server),
                Control::Network(network) => yapfast_discord::net::apply_worker_config(network),
                Control::Effects(prefs) => {
                    let prefs = prefs.validated();
                    if prefs != self.filter.prefs {
                        let rate = prefs.rate(self.filter.normal);
                        self.filter.reconfigure |= self.fps != rate;
                        self.fps = rate;
                        self.filter.dirty = true;
                        self.filter.prefs = prefs;
                        if !prefs.filters() {
                            self.filter = effects::Filter::new(self.filter.normal, prefs);
                            self.filter.dirty = true;
                            self.filter.reconfigure = true;
                        }
                        self.thumbnail = None;
                        self.thumbnail_rx = None;
                        self.last_local_preview = None;
                        self.preview_due =
                            (self.streaming && !self.hide_preview).then(Instant::now);
                        if let Some(video) = self.video.as_mut() {
                            video.pending_keyframe = true;
                            video.sender.set_frame_rate(rate);
                        }
                    }
                }
                Control::Switch(source) => switch = Some(source),
                Control::IncludeAudioPid(pid) if self.include_audio_pid != pid => {
                    self.include_audio_pid = pid;
                    if let Some(video) = self.video.as_mut()
                        && let Some(sound) = video.sound.as_mut()
                    {
                        sound.set_include_pid(pid);
                    }
                }
                Control::HidePreview(hide) => {
                    self.hide_preview = hide;
                    if hide {
                        self.preview_due = None;
                        self.thumbnail = None;
                        self.thumbnail_rx = None;
                    } else if self.streaming {
                        self.preview_due = Some(Instant::now());
                    }
                }
                Control::ReplaySound(on) => self.replay.audio.select(on),
                Control::ReplayEnabled(enabled) => {
                    self.replay.set_enabled(enabled);
                    if enabled && let Some(video) = self.video.as_mut() {
                        video.pending_keyframe = true;
                    }
                }
                Control::Conversation { path, audio } => {
                    let (w, h) = self
                        .video
                        .as_ref()
                        .map(|video| video.encoder.size())
                        .unwrap_or((0, 0));
                    if self.replay.enabled
                        && !self.replay.has_keyframe()
                        && let Some(video) = self.video.as_mut()
                    {
                        video.pending_keyframe = true;
                    }
                    self.replay.save_with_audio(w, h, path, Some(audio), report);
                }
                Control::SaveClip { path } => {
                    let (w, h) = self
                        .video
                        .as_ref()
                        .map(|video| video.encoder.size())
                        .unwrap_or((0, 0));
                    if self.replay.enabled
                        && !self.replay.has_keyframe()
                        && let Some(video) = self.video.as_mut()
                    {
                        video.pending_keyframe = true;
                    }
                    self.replay.save_clip(w, h, path, report);
                }
                _ => {}
            }
        }
        match self.video.as_ref().map(|video| video.sender.link()) {
            Some(Link::Connected) if !self.streaming => {
                self.streaming = true;
                self.preview_due = (!self.hide_preview).then(Instant::now);
                report(Report::Streaming);
            }
            Some(Link::Connecting) if self.streaming => {
                self.streaming = false;
                self.preview_due = None;
                report(Report::ShareReconnecting);
            }
            // Discord ends the connection when it moves the stream to
            // another server, which then arrives as another Send.
            Some(Link::Ended(reason)) if self.server.is_none() => {
                if self.streaming {
                    self.streaming = false;
                    self.preview_due = None;
                    report(Report::ShareReconnecting);
                }
                self.lost_link(reason, report);
            }
            _ => self.lost = None,
        }
        self.poll_thumbnail();
        if let Some(thumbnail) = self.thumbnail.take()
            && !self.hide_preview
        {
            report(Report::Preview { thumbnail });
        }
        if let Some(video) = self.video.as_mut()
            && self.streaming
            && video.measured.0.elapsed() >= SENDING_EVERY
        {
            report(Report::Sending(video.sending(self.fps)));
        }
        Ok(switch)
    }
}

/// Whether a picture is black, as a screen is before what's shared draws:
/// Discord's client waits for one that isn't before sending a preview.
fn is_black(picture: &I420Buffer) -> bool {
    let (y, _, _) = picture.data();
    // Black's luma is 16; some of a picture of anything is brighter.
    y.iter().step_by(7).all(|&luma| luma <= 24)
}

/// Scales `picture` to fit `THUMBNAIL_WIDTH` by `THUMBNAIL_HEIGHT` (512x288)
/// RGBA on the capture thread so JPEG + base64 encoding runs off-thread.
fn thumbnail_rgba(picture: &I420Buffer, scratch: &mut Vec<u8>) -> (u32, u32, Vec<u8>) {
    let (width, height) = fit(
        picture.width(),
        picture.height(),
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
    );
    let pixel_count = width as usize * height as usize;
    let mut rgba = vec![0; pixel_count * 4];
    as_i420(picture).to_rgba(scratch, &mut rgba, width, height);
    (width, height, rgba)
}

/// Encodes a pre-scaled 512x288 RGBA preview into a quality-92 JPEG data URI.
fn encode_thumbnail_jpeg(width: u32, height: u32, mut rgba: Vec<u8>) -> Result<String> {
    use base64::Engine;
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    let pixel_count = width as usize * height as usize;
    for i in 0..pixel_count {
        let src = i * 4;
        let dst = i * 3;
        rgba[dst] = rgba[src];
        rgba[dst + 1] = rgba[src + 1];
        rgba[dst + 2] = rgba[src + 2];
    }
    let mut jpeg = vec![];
    JpegEncoder::new_with_quality(&mut jpeg, 92).encode(
        &rgba[..pixel_count * 3],
        width,
        height,
        ExtendedColorType::Rgb8,
    )?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(jpeg)
    ))
}

/// How a watched stream's sound plays, and Yapfast's word on hearing it.
struct Sound {
    speakers: Option<String>,
    hearing: Arc<AtomicBool>,
    volume: Arc<stream_audio::Volume>,
    controls: channel::Receiver<Control>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StallAction {
    RequestKeyframe,
    ResetPipeline,
    ReconnectWatch,
}

/// Escalates from requesting a keyframe to resetting video and then reopening
/// the watch. Startup and audio-only gaps get more time for codec negotiation
/// and the sender's static-screen keepalive.
struct WatchStallMonitor {
    stall: Option<(Instant, bool)>,
    baseline: (u64, u64, u64),
    stage: u8,
    paused: bool,
}

impl WatchStallMonitor {
    fn new(_now: Instant, telemetry: (u64, u64, u64)) -> Self {
        Self {
            stall: None,
            baseline: telemetry,
            stage: 0,
            paused: false,
        }
    }

    fn note_picture(&mut self, _now: Instant, telemetry: (u64, u64, u64)) {
        self.stall = None;
        self.baseline = telemetry;
        self.stage = 0;
    }

    fn set_paused(&mut self, paused: bool, telemetry: (u64, u64, u64)) {
        if self.paused != paused || paused {
            self.paused = paused;
            self.stall = None;
            self.baseline = telemetry;
            self.stage = 0;
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        shown: bool,
        frames_fed_since_picture: u32,
        telemetry: (u64, u64, u64),
    ) -> Option<StallAction> {
        if self.paused {
            self.stall = None;
            self.baseline = telemetry;
            self.stage = 0;
            return None;
        }
        let video_delta = telemetry.0.saturating_sub(self.baseline.0);
        let audio_delta = telemetry.1.saturating_sub(self.baseline.1);
        let errors_delta = telemetry.2.saturating_sub(self.baseline.2);
        let stalled_video = frames_fed_since_picture > 0 || video_delta > 0;
        if !(stalled_video || errors_delta > 0 || audio_delta > 0) {
            self.stall = None;
            return None;
        }
        let active_video_stall = shown && stalled_video;
        let (keyframe, reset, reconnect) = if active_video_stall {
            (
                Duration::from_millis(700),
                Duration::from_millis(2400),
                Duration::from_secs(6),
            )
        } else {
            (
                Duration::from_millis(1500),
                Duration::from_secs(4),
                Duration::from_secs(10),
            )
        };
        let (started, was_active_video_stall) =
            *self.stall.get_or_insert((now, active_video_stall));
        if was_active_video_stall != active_video_stall {
            self.stall = Some((now, active_video_stall));
            self.stage = 0;
            return None;
        }
        let stalled_for = now.saturating_duration_since(started);
        // On a healthy static screen with flowing audio, tolerate an isolated single
        // transient transport error (nudge Stage 1 once, never tear down the stream);
        // only sustained/repeated errors (`errors_delta >= 3`) break static-audio-only.
        let static_audio_only = shown && !stalled_video && errors_delta < 3;
        if self.stage < 1 && stalled_for >= keyframe {
            self.stage = 1;
            Some(StallAction::RequestKeyframe)
        } else if !static_audio_only && self.stage < 2 && stalled_for >= reset {
            self.stage = 2;
            Some(StallAction::ResetPipeline)
        } else if !static_audio_only && self.stage < 3 && stalled_for >= reconnect {
            self.stage = 3;
            Some(StallAction::ReconnectWatch)
        } else {
            None
        }
    }
}

const BASE_PLAYOUT_BUFFER: Duration = Duration::from_millis(35);
const MAX_PLAYOUT_BUFFER: Duration = Duration::from_millis(480);
const PLAYOUT_RAMP_UP_US: u64 = 2_000;
const PLAYOUT_DECAY_PER_SEC_US: u64 = 20_000;
const PLAYOUT_JITTER_HEADROOM_US: u64 = 16_000;
const PLAYOUT_GAP_RESET: Duration = Duration::from_millis(750);
const PLAYOUT_BYPASS_PENDING: usize = 40;
const PLAYOUT_UI_ACTIVE_WINDOW: Duration = Duration::from_millis(150);
const PLAYOUT_DRIFT_WINDOW_FRAMES: u32 = 60;
const MAX_SUBMITTED_META: usize = 16;
const RECOVERED_SOFT_PLI_INTERVAL: Duration = Duration::from_millis(450);
const RECOVERED_FIR_NUDGE_AFTER: Duration = Duration::from_secs(2);
const RECOVERED_FIR_NUDGE_INTERVAL: Duration = Duration::from_secs(2);

/// H264 and H265 can recover isolated decode glitches via soft PLI while
/// continuing playback; AV1 inherits adaptive CDF entropy tables across
/// references so any decode error must immediately flush and send PLI+FIR.
fn allows_soft_pli_on_decode_error(codec: Codec) -> bool {
    matches!(codec, Codec::H264 | Codec::H265)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameMeta {
    timestamp: u32,
    received_at: Instant,
    keyframe: bool,
    keyframe_gen: u64,
}

fn push_submitted_meta(queue: &mut VecDeque<FrameMeta>, meta: FrameMeta) {
    while queue.len() >= MAX_SUBMITTED_META {
        queue.pop_front();
    }
    queue.push_back(meta);
}

/// Keeps `submitted_meta` synchronized with FFmpeg's internal frame queue on
/// `Decoder::decode` error paths (`CorruptFrame { input_pending }` vs accepted input).
fn reconcile_submitted_meta_on_decode_error(
    queue: &mut VecDeque<FrameMeta>,
    incoming: FrameMeta,
    is_corrupt: bool,
    input_pending: bool,
) -> u32 {
    if is_corrupt {
        if input_pending {
            // Drained an older queued frame that failed export; `incoming` was NOT accepted.
            queue.pop_front();
        } else {
            // `incoming` was accepted and one frame exited as corrupt (+1 - 1).
            push_submitted_meta(queue, incoming);
            queue.pop_front();
        }
    }
    queue.len() as u32
}

#[derive(Default)]
struct RecoveredEscalator {
    since: Option<Instant>,
    last_soft_pli: Option<Instant>,
    last_fir_nudge: Option<Instant>,
}

impl RecoveredEscalator {
    fn reset(&mut self) {
        self.since = None;
        self.last_soft_pli = None;
        self.last_fir_nudge = None;
    }

    /// Returns `(send_soft_pli, send_fir_nudge)` for a decoded picture.
    fn on_picture(&mut self, now: Instant, recovered: bool) -> (bool, bool) {
        if !recovered {
            self.reset();
            return (false, false);
        }
        let started = *self.since.get_or_insert(now);
        let fir_due = now.saturating_duration_since(started) >= RECOVERED_FIR_NUDGE_AFTER
            && self
                .last_fir_nudge
                .is_none_or(|t| now.saturating_duration_since(t) >= RECOVERED_FIR_NUDGE_INTERVAL);
        if fir_due {
            self.last_fir_nudge = Some(now);
            self.last_soft_pli = Some(now);
            return (false, true);
        }
        let soft_due = self
            .last_soft_pli
            .is_none_or(|t| now.saturating_duration_since(t) >= RECOVERED_SOFT_PLI_INTERVAL);
        if soft_due {
            self.last_soft_pli = Some(now);
        }
        (soft_due, false)
    }
}

fn rtp_ticks_to_us(ticks: i32) -> i64 {
    (i64::from(ticks) * 1_000_000) / 90_000
}

fn instant_diff_us(a: Instant, b: Instant) -> i64 {
    if a >= b {
        a.saturating_duration_since(b)
            .as_micros()
            .min(i64::MAX as u128) as i64
    } else {
        -(b.saturating_duration_since(a)
            .as_micros()
            .min(i64::MAX as u128) as i64)
    }
}

fn shift_instant(base: Instant, delta_us: i64) -> Instant {
    if delta_us >= 0 {
        base + Duration::from_micros(delta_us as u64)
    } else {
        base.checked_sub(Duration::from_micros(delta_us.unsigned_abs()))
            .unwrap_or(base)
    }
}

/// Adaptive 90 kHz RTP-timestamp playout pacer with a small jitter buffer.
///
/// Absorbs UDP jitter and live RTX retransmission bursts without delaying the
/// first frame or static-screen clicks, and catches up smoothly when reorder
/// recovery releases a burst instead of dumping frames faster than the UI
/// converter can display them.
struct PlayoutPacer {
    anchor_rtp: Option<u32>,
    rx_anchor: Option<Instant>,
    play_anchor: Option<Instant>,
    last_rtp: Option<u32>,
    last_publish: Option<Instant>,
    frame_interval_us: u64,
    since_reset: u32,
    target_delay_us: u64,
    current_delay_us: u64,
    last_decay_at: Option<Instant>,
    drift_frames: u32,
    drift_min_rx_offset_us: i64,
}

impl PlayoutPacer {
    fn new() -> Self {
        Self {
            anchor_rtp: None,
            rx_anchor: None,
            play_anchor: None,
            last_rtp: None,
            last_publish: None,
            frame_interval_us: 16_667,
            since_reset: 0,
            target_delay_us: BASE_PLAYOUT_BUFFER.as_micros() as u64,
            current_delay_us: 0,
            last_decay_at: None,
            drift_frames: 0,
            drift_min_rx_offset_us: i64::MAX,
        }
    }

    fn reset(&mut self) {
        self.anchor_rtp = None;
        self.rx_anchor = None;
        self.play_anchor = None;
        self.last_rtp = None;
        self.last_publish = None;
        self.since_reset = 0;
        self.current_delay_us = 0;
        self.drift_frames = 0;
        self.drift_min_rx_offset_us = i64::MAX;
    }

    fn target_delay_ms(&self) -> u32 {
        (self.target_delay_us / 1_000) as u32
    }

    fn current_delay_ms(&self) -> u32 {
        (self.current_delay_us / 1_000) as u32
    }

    fn compute_wait(
        &mut self,
        now: Instant,
        rtp: Option<u32>,
        received_at: Option<Instant>,
        pending_frames: usize,
        ui_active: bool,
    ) -> Duration {
        let base_us = BASE_PLAYOUT_BUFFER.as_micros() as u64;
        let max_us = MAX_PLAYOUT_BUFFER.as_micros() as u64;
        if let Some(prev) = self.last_decay_at {
            let dt_us = now
                .saturating_duration_since(prev)
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            let decay = dt_us.saturating_mul(PLAYOUT_DECAY_PER_SEC_US) / 1_000_000;
            self.target_delay_us = self.target_delay_us.saturating_sub(decay).max(base_us);
        }
        self.last_decay_at = Some(now);

        if !ui_active || pending_frames >= PLAYOUT_BYPASS_PENDING {
            self.reset();
            self.last_publish = Some(now);
            return Duration::ZERO;
        }
        let Some(ts) = rtp else {
            self.last_publish = Some(now);
            return Duration::ZERO;
        };
        let rx = received_at.unwrap_or(now);
        let wall_gap = self
            .last_publish
            .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
        let mut discontinuity = false;
        if let Some(prev_ts) = self.last_rtp {
            let step_ticks = ts.wrapping_sub(prev_ts);
            if step_ticks == 0 || step_ticks > 90 * 250 {
                discontinuity = true;
            } else if step_ticks <= 90 * 100 {
                let step_us = (u64::from(step_ticks) * 1_000_000) / 90_000;
                self.frame_interval_us =
                    ((self.frame_interval_us * 7 + step_us) / 8).clamp(4_000, 100_000);
            }
        }
        let (Some(mut a_rtp), Some(mut a_rx), Some(mut a_play)) =
            (self.anchor_rtp, self.rx_anchor, self.play_anchor)
        else {
            self.anchor_rtp = Some(ts);
            self.rx_anchor = Some(rx);
            self.play_anchor = Some(now);
            self.last_rtp = Some(ts);
            self.last_publish = Some(now);
            self.since_reset = 1;
            self.current_delay_us = 0;
            self.drift_frames = 0;
            self.drift_min_rx_offset_us = i64::MAX;
            return Duration::ZERO;
        };
        if wall_gap > PLAYOUT_GAP_RESET || discontinuity {
            self.anchor_rtp = Some(ts);
            self.rx_anchor = Some(rx);
            self.play_anchor = Some(now);
            self.last_rtp = Some(ts);
            self.last_publish = Some(now);
            self.since_reset = 1;
            self.current_delay_us = 0;
            self.drift_frames = 0;
            self.drift_min_rx_offset_us = i64::MAX;
            return Duration::ZERO;
        }

        let rtp_delta_us = rtp_ticks_to_us(ts.wrapping_sub(a_rtp) as i32);
        // Keep the earliest transit time as the baseline. If a burst starts
        // the clock, its later frames reveal the reserve we already have.
        let expected_rx = shift_instant(a_rx, rtp_delta_us);
        let rx_offset_us = instant_diff_us(rx, expected_rx);
        if rx_offset_us < 0 {
            a_rx = shift_instant(a_rx, rx_offset_us);
            a_play = shift_instant(a_play, rx_offset_us);
            self.current_delay_us = self
                .current_delay_us
                .saturating_add(rx_offset_us.unsigned_abs());
            self.drift_min_rx_offset_us = 0;
        } else {
            self.drift_min_rx_offset_us = self.drift_min_rx_offset_us.min(rx_offset_us);
            let desired = (rx_offset_us as u64)
                .saturating_add(PLAYOUT_JITTER_HEADROOM_US)
                .min(max_us);
            if desired > self.target_delay_us {
                self.target_delay_us = desired;
            }
        }
        self.drift_frames += 1;
        if self.drift_frames >= PLAYOUT_DRIFT_WINDOW_FRAMES {
            if self.drift_min_rx_offset_us > 1_000 && self.drift_min_rx_offset_us < i64::MAX {
                let adjust = (self.drift_min_rx_offset_us / 2).min(self.current_delay_us as i64);
                a_rx = shift_instant(a_rx, adjust);
                a_play = shift_instant(a_play, adjust);
                self.current_delay_us -= adjust as u64;
            }
            self.drift_frames = 0;
            self.drift_min_rx_offset_us = i64::MAX;
        }

        // Frame-threaded HEVC drains frame 0 immediately via `receive_sync()`,
        // then fills 2-3 worker slots before outputting frame 1; re-anchor
        // once on that initial pipeline offset instead of running perpetually late.
        if self.since_reset == 1 && pending_frames < 4 {
            let expected_play = shift_instant(a_play, rtp_delta_us);
            if instant_diff_us(now, expected_play) > 20_000 {
                self.anchor_rtp = Some(ts);
                self.rx_anchor = Some(rx);
                self.play_anchor = Some(now);
                self.last_rtp = Some(ts);
                self.last_publish = Some(now);
                self.since_reset = 2;
                self.current_delay_us = 0;
                return Duration::ZERO;
            }
        }

        if self.current_delay_us < self.target_delay_us && rx_offset_us >= 0 {
            self.current_delay_us =
                (self.current_delay_us + PLAYOUT_RAMP_UP_US).min(self.target_delay_us);
        } else if self.current_delay_us > self.target_delay_us {
            // Only shorten the interval for real excess delay. A full queue
            // immediately after a network pause is the reserve for the next one.
            let trim = if self.current_delay_us > max_us || pending_frames >= 32 {
                self.frame_interval_us / 4
            } else {
                self.frame_interval_us / 40
            };
            self.current_delay_us = self
                .current_delay_us
                .saturating_sub(trim)
                .max(self.target_delay_us);
        }
        let due = shift_instant(a_play, rtp_delta_us + self.current_delay_us as i64);
        let wait = if due > now {
            (due - now).min(Duration::from_millis(180))
        } else {
            // After an underrun, pace subsequent frames from this picture
            // instead of racing through them to meet an expired deadline.
            self.current_delay_us =
                (self.current_delay_us + instant_diff_us(now, due) as u64).min(max_us);
            Duration::ZERO
        };

        if rtp_delta_us >= 10_000_000 {
            a_rtp = ts;
            a_rx = shift_instant(a_rx, rtp_delta_us);
            a_play = shift_instant(a_play, rtp_delta_us);
        }

        self.anchor_rtp = Some(a_rtp);
        self.rx_anchor = Some(a_rx);
        self.play_anchor = Some(a_play);
        self.last_rtp = Some(ts);
        self.last_publish = Some(now + wait);
        self.since_reset = self.since_reset.saturating_add(1);
        wait
    }
}

/// Grace window after the UI hides a watched stream before the worker stops
/// writing decoded I420 frames into shared memory (avoids churn on brief layout switches).
const WATCH_HIDE_GRACE: Duration = Duration::from_millis(500);

/// One retained decoder frame (or a compact I420 copy) held only while a
/// watched stream is hidden, so static pictures changed while hidden appear
/// immediately when the stream becomes visible again.
#[derive(Default)]
struct HiddenI420 {
    direct: Option<crate::decode::RetainedFrame>,
    small_since: Option<Instant>,
    width: u32,
    height: u32,
    color: crate::picture::ColorInfo,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl HiddenI420 {
    fn keep(&mut self, picture: &crate::decode::Picture<'_>, now: Instant) {
        self.width = picture.width;
        self.height = picture.height;
        self.color = picture.color;
        self.direct = picture.retain();
        let need = if self.direct.is_some() {
            0
        } else {
            self.width as usize * self.height as usize
        };
        if self.y.capacity() > need.saturating_mul(2).max(512 * 1024) {
            if now.saturating_duration_since(*self.small_since.get_or_insert(now))
                >= Duration::from_secs(2)
            {
                self.y = vec![];
                self.u = vec![];
                self.v = vec![];
                self.small_since = None;
            }
        } else {
            self.small_since = None;
        }
        if self.direct.is_none() {
            self.copy_from(picture.i420());
        }
    }

    fn copy_from(&mut self, pic: crate::picture::I420<'_>) {
        let (w, h) = (pic.width, pic.height);
        let cw = w.div_ceil(2) as usize;
        let ch = h.div_ceil(2) as usize;
        self.width = w;
        self.height = h;
        self.color = pic.color;
        self.y.resize((w as usize) * (h as usize), 0);
        self.u.resize(cw * ch, 128);
        self.v.resize(cw * ch, 128);
        for (row, dst) in self.y.chunks_exact_mut(w as usize).enumerate() {
            let src_off = row * pic.strides[0] as usize;
            dst.copy_from_slice(&pic.y[src_off..src_off + w as usize]);
        }
        for (row, dst) in self.u.chunks_exact_mut(cw).enumerate() {
            let src_off = row * pic.strides[1] as usize;
            dst.copy_from_slice(&pic.u[src_off..src_off + cw]);
        }
        for (row, dst) in self.v.chunks_exact_mut(cw).enumerate() {
            let src_off = row * pic.strides[2] as usize;
            dst.copy_from_slice(&pic.v[src_off..src_off + cw]);
        }
    }

    fn as_i420(&self) -> crate::picture::I420<'_> {
        if let Some(owned) = &self.direct {
            return owned.i420();
        }
        let cw = self.width.div_ceil(2);
        crate::picture::I420 {
            width: self.width,
            height: self.height,
            y: &self.y,
            u: &self.u,
            v: &self.v,
            strides: [self.width, cw, cw],
            color: self.color,
        }
    }
}

struct WatchState {
    max_width: u32,
    max_height: u32,
    decoder_has_picture: bool,
    decoder_needs_h264_params: bool,
    decoder_needs_hevc_params: bool,
    decoder_needs_av1_params: bool,
    consecutive_failures: u32,
    frames_fed_since_picture: u32,
    recovered_count: u64,
    recovered_escalator: RecoveredEscalator,
    soft_pli_count: u64,
    fir_nudge_count: u64,
    hard_pli_count: u64,
    failures: u64,
    corrupt_count: u64,
    flush_count: u64,
    shown: bool,
    reconnecting_reported: bool,
    awaiting_post_reconnect_picture: bool,
    started: Instant,
    last_picture: Instant,
    max_picture_gap: Duration,
    last_picture_at: Option<Instant>,
    last_decoded_at: Option<Instant>,
    pacer: PlayoutPacer,
    last_taken_frames: u64,
    last_taken_at: Instant,
    decoded_total: u64,
    published: u64,
    publish_errors: u64,
    stats_at: Instant,
    stats_decoded: u32,
    stats_frames: u32,
    stats_bytes: u64,
    stats_taken_base: u64,
    last_width: u32,
    last_height: u32,
    last_codec: Option<Codec>,
    hidden_since: Option<Instant>,
    hidden_frame: Option<HiddenI420>,
    retry_hidden: Option<Instant>,
    scratch: Vec<u8>,
}

impl WatchState {
    fn cache_hidden(
        &mut self,
        writer: &Writer,
        picture: &crate::decode::Picture<'_>,
        now: Instant,
    ) -> bool {
        if writer.watch_visible() {
            self.hidden_since = None;
            return false;
        }
        let since = *self.hidden_since.get_or_insert(now);
        if now.saturating_duration_since(since) < WATCH_HIDE_GRACE || !writer.defer_watch_picture()
        {
            return false;
        }
        self.hidden_frame
            .get_or_insert_with(Default::default)
            .keep(picture, now);
        self.last_picture = now;
        true
    }

    fn begin_reconnect(&mut self) {
        self.hidden_frame = None;
        self.awaiting_post_reconnect_picture = true;
        self.decoder_has_picture = false;
        self.last_width = 0;
        self.last_height = 0;
        self.pacer.reset();
    }

    fn write_i420_to_shared(
        &mut self,
        pic: crate::picture::I420<'_>,
        writer: &mut Writer,
    ) -> Result<(u32, u32)> {
        let (width, height) = (pic.width, pic.height);
        let (dst_w, dst_h) =
            if writer.fits(width, height) && width <= self.max_width && height <= self.max_height {
                (width, height)
            } else {
                fit(width, height, self.max_width, self.max_height)
            };
        writer.write_video(pic, dst_w, dst_h, &mut self.scratch)?;
        Ok((dst_w, dst_h))
    }

    /// When the UI transitions a hidden watched stream back to visible,
    /// immediately republishes the latest valid I420 frame captured while hidden
    /// so static pictures show up-to-date content without waiting for a new RTP packet.
    fn republish_hidden_if_requested(
        &mut self,
        writer: &mut Writer,
        report: &mut dyn FnMut(Report),
    ) -> bool {
        if !writer.watch_visible()
            || (!writer.take_watch_refresh()
                && !self.retry_hidden.is_some_and(|at| Instant::now() >= at))
        {
            return false;
        }
        self.hidden_since = None;
        self.retry_hidden = None;
        let Some(cached) = self.hidden_frame.take() else {
            return false;
        };
        let (width, height) = (cached.width, cached.height);
        let write_result = {
            let pic = cached.as_i420();
            let (dst_w, dst_h) = if writer.fits(width, height)
                && width <= self.max_width
                && height <= self.max_height
            {
                (width, height)
            } else {
                fit(width, height, self.max_width, self.max_height)
            };
            writer.write_video(pic, dst_w, dst_h, &mut self.scratch)
        };
        match write_result {
            Ok(()) => {
                self.last_width = width;
                self.last_height = height;
                self.last_picture_at = self.last_decoded_at;
                self.published = self.published.saturating_add(1);
                self.stats_frames = self.stats_frames.saturating_add(1);
                self.awaiting_post_reconnect_picture = false;
                if !self.shown || self.reconnecting_reported {
                    self.shown = true;
                    self.reconnecting_reported = false;
                    report(Report::Streaming);
                }
                true
            }
            Err(error) => {
                self.publish_errors = self.publish_errors.saturating_add(1);
                self.hidden_frame = Some(cached);
                self.retry_hidden = Some(Instant::now() + Duration::from_secs(1));
                tracing::warn!(%error, width, height, "could not republish cached hidden frame");
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn maybe_report_stats(
        &mut self,
        now: Instant,
        writer: &Writer,
        link: &Link,
        paused: bool,
        waiting: bool,
        assembled_total: u64,
        packets_lost: u64,
        decoder_queue: u32,
        report: &mut dyn FnMut(Report),
    ) {
        let stats_elapsed = now.saturating_duration_since(self.stats_at);
        if stats_elapsed < Duration::from_secs(1) {
            return;
        }
        let elapsed_ms = stats_elapsed.as_millis().max(1) as u64;
        let taken_now = writer.taken_frames();
        let taken_delta = taken_now.saturating_sub(self.stats_taken_base);
        self.stats_taken_base = taken_now;
        let decoded_fps =
            ((u64::from(self.stats_decoded) * 1000 + elapsed_ms / 2) / elapsed_ms) as u32;
        let published_fps =
            ((u64::from(self.stats_frames) * 1000 + elapsed_ms / 2) / elapsed_ms) as u32;
        // Honest consumer metric: never fall back to worker published FPS when UI stops taking frames.
        let consumed_fps = ((taken_delta * 1000 + elapsed_ms / 2) / elapsed_ms) as u32;
        let kbps = (self.stats_bytes.saturating_mul(8) / elapsed_ms) as u32;
        let codec_name = match self.last_codec {
            Some(Codec::H264) => "H264",
            Some(Codec::H265) => "H265",
            Some(Codec::Vp8) => "VP8",
            Some(Codec::Av1) => "AV1",
            None => "",
        };
        let frame_age_ms = self
            .last_decoded_at
            .map_or(0, |at| now.saturating_duration_since(at).as_millis() as u64);
        let last_picture_age_ms = self
            .last_picture_at
            .map_or(0, |at| now.saturating_duration_since(at).as_millis() as u64);
        let visible = writer.watch_visible();
        let phase = if paused {
            crate::voice::StreamPhase::SenderPaused
        } else if matches!(link, Link::Ended(_)) {
            crate::voice::StreamPhase::Ended
        } else if matches!(link, Link::Connecting) {
            crate::voice::StreamPhase::Connecting
        } else if self.reconnecting_reported || self.awaiting_post_reconnect_picture {
            crate::voice::StreamPhase::Recovering
        } else if !visible {
            crate::voice::StreamPhase::Hidden
        } else if waiting && !self.shown {
            crate::voice::StreamPhase::WaitingForKeyframe
        } else if self.shown {
            if consumed_fps > 0 || last_picture_age_ms < 2_000 {
                crate::voice::StreamPhase::Displaying
            } else if decoded_fps > 0 {
                crate::voice::StreamPhase::Decoding
            } else {
                crate::voice::StreamPhase::Recovering
            }
        } else if self.decoded_total > 0 {
            crate::voice::StreamPhase::Decoding
        } else if assembled_total > 0 {
            crate::voice::StreamPhase::ReceivingMedia
        } else {
            crate::voice::StreamPhase::WaitingForKeyframe
        };
        report(Report::Watching(crate::voice::WatchStats {
            codec: codec_name.into(),
            width: self.last_width,
            height: self.last_height,
            fps: consumed_fps,
            kbps,
            phase,
            decoded_fps,
            published_fps,
            consumed_fps,
            assembled_frames: assembled_total,
            decoded_frames: self.decoded_total,
            published_frames: self.published,
            consumed_frames: taken_now,
            frame_age_ms,
            last_picture_age_ms,
            packets_lost,
            overwritten_frames: writer.overwritten_frames(),
            dropped_frames: self.failures.saturating_add(self.corrupt_count),
            decoder_queue,
            publish_errors: self.publish_errors,
        }));
        self.stats_at = now;
        self.stats_decoded = 0;
        self.stats_frames = 0;
        self.stats_bytes = 0;
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &mut self,
        picture: crate::decode::Picture<'_>,
        codec: Codec,
        meta: Option<FrameMeta>,
        wait_rx_us: u64,
        decode_us: u32,
        receiver: &mut StreamReceiver,
        writer: &mut Writer,
        stall: &mut WatchStallMonitor,
        stop: &AtomicBool,
        report: &mut dyn FnMut(Report),
    ) {
        let keyframe = meta.is_some_and(|m| m.keyframe);
        let keyframe_gen = meta.map_or(0, |m| m.keyframe_gen);
        let rtp_timestamp = meta.map(|m| m.timestamp);
        let received_at = meta.map(|m| m.received_at);
        let pace_started = Instant::now();
        // Defense in depth: never overwrite the last clean picture in shared memory
        // (or hidden cache) with a corrupt / missing-reference picture.
        if picture.recovered {
            self.recovered_count += 1;
            let (send_soft_pli, send_fir_nudge) =
                self.recovered_escalator.on_picture(pace_started, true);
            if send_fir_nudge {
                self.fir_nudge_count += 1;
                receiver.request_fir_nudge_for(keyframe_gen);
            } else if send_soft_pli {
                self.soft_pli_count += 1;
                receiver.request_soft_keyframe_for(keyframe_gen);
            }
            return;
        }
        self.decoder_has_picture = true;
        self.decoder_needs_h264_params = false;
        self.decoder_needs_hevc_params = false;
        self.decoder_needs_av1_params = false;
        self.consecutive_failures = 0;
        self.frames_fed_since_picture = 0;
        self.last_codec = Some(codec);
        self.decoded_total = self.decoded_total.saturating_add(1);
        self.stats_decoded = self.stats_decoded.saturating_add(1);
        receiver.note_decoded();
        self.last_decoded_at = Some(pace_started);
        self.recovered_escalator.on_picture(pace_started, false);

        let (width, height) = (picture.width, picture.height);
        self.last_width = width;
        self.last_height = height;

        if self.cache_hidden(writer, &picture, pace_started) {
            stall.note_picture(pace_started, receiver.telemetry());
            return;
        }

        let taken_now = writer.taken_frames();
        if taken_now != self.last_taken_frames {
            self.last_taken_frames = taken_now;
            self.last_taken_at = pace_started;
        }
        let ui_active = self.published > 0
            && pace_started.saturating_duration_since(self.last_taken_at)
                < PLAYOUT_UI_ACTIVE_WINDOW;
        let wait = self.pacer.compute_wait(
            pace_started,
            rtp_timestamp,
            received_at,
            receiver.pending_frames(),
            ui_active,
        );
        if !wait.is_zero() {
            let deadline = pace_started + wait;
            while !stop.load(Ordering::Relaxed)
                && receiver.pending_frames() < PLAYOUT_BYPASS_PENDING
            {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let rem = deadline - now;
                let step = if rem > Duration::from_millis(2) {
                    (rem - Duration::from_millis(1)).min(Duration::from_millis(8))
                } else {
                    Duration::from_millis(1)
                };
                std::thread::sleep(step);
            }
        }
        let pace_us = pace_started.elapsed().as_micros() as u64;

        let write_started = Instant::now();
        let write_result = self.write_i420_to_shared(picture.i420(), writer);
        let write_us = write_started.elapsed().as_micros() as u64;
        if let Err(error) = write_result {
            self.hidden_frame
                .get_or_insert_with(Default::default)
                .keep(&picture, pace_started);
            self.retry_hidden = Some(Instant::now() + Duration::from_secs(1));
            self.publish_errors = self.publish_errors.saturating_add(1);
            tracing::warn!(
                %error,
                width,
                height,
                errors = self.publish_errors,
                "failed to publish decoded stream frame to shared memory"
            );
            return;
        }
        self.hidden_frame = None;
        self.retry_hidden = None;
        let now_picture = Instant::now();
        let gap = now_picture.saturating_duration_since(self.last_picture);
        if self.published > 0 {
            self.max_picture_gap = self.max_picture_gap.max(gap);
        }
        self.last_picture = now_picture;
        self.last_picture_at = Some(now_picture);
        stall.note_picture(now_picture, receiver.telemetry());
        self.awaiting_post_reconnect_picture = false;
        if !self.shown || self.reconnecting_reported {
            let first = !self.shown;
            self.shown = true;
            self.reconnecting_reported = false;
            if first {
                tracing::info!(width, height, ?codec, "showing the stream");
            }
            report(Report::Streaming);
            if first {
                tracing::info!(
                    target: "yapfast_stream",
                    elapsed_ms = self.started.elapsed().as_millis() as u64,
                    width,
                    height,
                    ?codec,
                    "stream first frame"
                );
            }
        }
        self.published += 1;
        self.stats_frames = self.stats_frames.saturating_add(1);
        if gap >= Duration::from_millis(100) && self.published > 1 {
            tracing::info!(
                target: "yapfast_stream",
                gap_ms = gap.as_millis() as u64,
                wait_rx_ms = wait_rx_us / 1000,
                decode_us,
                write_us,
                pace_us,
                elapsed_ms = self.started.elapsed().as_millis() as u64,
                published = self.published,
                overwritten = writer.overwritten_frames(),
                ?codec,
                keyframe,
                recovered = picture.recovered,
                failures = self.failures,
                corrupt = self.corrupt_count,
                flushes = self.flush_count,
                soft_plis = self.soft_pli_count,
                hard_plis = self.hard_pli_count,
                "stream worker video gap >= 100ms"
            );
        }
    }
}

/// Target Instant Replay rolling window for watched/shared Go Live streams.
const REPLAY_WINDOW: Duration = Duration::from_secs(30);
/// Hard spool cap for buffered compressed video packets per stream (stored in
/// OS-managed anonymous temp segments, not process private heap).
const REPLAY_MAX_BYTES: usize = 48 * 1024 * 1024;
/// Soft segment rotation threshold on keyframes so old GOPs reclaim temp files promptly.
const REPLAY_SEGMENT_SOFT_BYTES: u64 = 4 * 1024 * 1024;
/// Hard segment rotation threshold when a stream goes long without a keyframe.
const REPLAY_SEGMENT_HARD_BYTES: u64 = 8 * 1024 * 1024;
/// Write buffer size for the active replay spool segment.
const REPLAY_SPOOL_BUF_BYTES: usize = 64 * 1024;
/// Bounded non-blocking frame queue to the background replay spool thread.
const REPLAY_SPOOL_QUEUE_CAPACITY: usize = 64;
/// Maximum buffered 20 ms Opus audio packets (~42 s, ~330 KiB flat ring).
const REPLAY_MAX_AUDIO_PACKETS: usize = 2100;
/// Maximum retention for audio packets before eviction.
const REPLAY_AUDIO_KEEP: Duration = Duration::from_secs(40);
/// Target maximum interval between keyframes while Instant Replay is active so
/// long/infinite-GOP Go Live streams keep clean GOP boundaries inside the
/// rolling 30 s / 48 MiB spool cap.
const REPLAY_KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);
/// Minimum spacing between Instant Replay keyframe requests while waiting for
/// a fresh keyframe.
const REPLAY_KEYFRAME_RETRY: Duration = Duration::from_secs(2);
/// Backoff interval if a remote encoder ignores initial PLI/FIR nudges.
const REPLAY_KEYFRAME_BACKOFF: Duration = Duration::from_secs(5);

/// Opens an anonymous temp file for replay spooling that the OS deletes
/// automatically when the last handle closes — including on crash or kill.
#[cfg(windows)]
fn open_temp_spool_file() -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x0000_0100;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("yapfast-replay-{pid}-{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_ALL)
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(&path)
        {
            Ok(file) => return Ok(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create unique replay spool file",
    ))
}

#[cfg(not(windows))]
fn open_temp_spool_file() -> std::io::Result<std::fs::File> {
    tempfile::tempfile()
}

#[derive(Clone, Copy)]
struct ReplayVideoEntry {
    codec: Codec,
    keyframe: bool,
    received_at: Instant,
    rtp_ts: u32,
    seg_id: u64,
    offset: u64,
    len: u32,
}

struct ActiveSegment {
    id: u64,
    writer: BufWriter<std::fs::File>,
    len: u64,
}

/// Immutable sealed spool segment shared between [`ReplayBuffer`] and any
/// in-flight clip remux job via `Arc`; never reopened by path.
struct SealedSegment {
    file: Mutex<std::fs::File>,
}

impl SealedSegment {
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        file.seek(SeekFrom::Start(offset))
            .context("could not seek replay spool segment")?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf)
            .context("could not read replay spool segment")?;
        Ok(buf)
    }
}

#[derive(Clone, Copy)]
struct ReplayAudioMeta {
    received_at: Instant,
    rtp_ts: u32,
    ssrc: u32,
    len: u16,
}

#[derive(Default)]
struct ReplayAudioInner {
    meta: VecDeque<ReplayAudioMeta>,
    bytes: VecDeque<u8>,
}

struct ReplayAudioPacket {
    received_at: Instant,
    rtp_ts: u32,
    ssrc: u32,
    data: Vec<u8>,
}

struct ReplayAudioBuffer {
    enabled: AtomicBool,
    selected: AtomicBool,
    inner: Mutex<ReplayAudioInner>,
}

impl Default for ReplayAudioBuffer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ReplayAudioBuffer {
    fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            selected: AtomicBool::new(true),
            inner: Mutex::new(ReplayAudioInner::default()),
        }
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.clear();
        }
    }

    fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.meta.clear();
        inner.meta.shrink_to_fit();
        inner.bytes.clear();
        inner.bytes.shrink_to_fit();
    }

    fn select(&self, on: bool) {
        self.selected.store(on, Ordering::Release);
        if !on {
            self.clear();
        }
    }

    fn push(&self, sound: &ReceivedSound) {
        self.push_at(Instant::now(), sound.ssrc, sound.timestamp, &sound.data);
    }

    fn push_at(&self, received_at: Instant, ssrc: u32, rtp_ts: u32, data: &[u8]) {
        if !self.enabled.load(Ordering::Relaxed)
            || !self.selected.load(Ordering::Acquire)
            || data.is_empty()
            || data.len() > 4096
        {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.enabled.load(Ordering::Relaxed) || !self.selected.load(Ordering::Acquire) {
            return;
        }
        inner.meta.push_back(ReplayAudioMeta {
            received_at,
            rtp_ts,
            ssrc,
            len: data.len() as u16,
        });
        inner.bytes.extend(data);
        while inner.meta.len() > REPLAY_MAX_AUDIO_PACKETS
            || inner.meta.front().is_some_and(|p| {
                received_at.saturating_duration_since(p.received_at) > REPLAY_AUDIO_KEEP
            })
        {
            if let Some(removed) = inner.meta.pop_front() {
                let drop_len = usize::from(removed.len).min(inner.bytes.len());
                inner.bytes.drain(..drop_len);
            }
        }
    }

    fn snapshot_window(&self, start: Instant, end: Instant) -> Vec<ReplayAudioPacket> {
        let lower = start
            .checked_sub(Duration::from_millis(40))
            .unwrap_or(start);
        let upper = end + Duration::from_millis(40);
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (front, back) = inner.bytes.as_slices();
        let mut out = Vec::new();
        let mut offset = 0usize;
        for m in &inner.meta {
            let len = usize::from(m.len);
            if m.received_at >= lower && m.received_at <= upper {
                let mut data = Vec::with_capacity(len);
                let end_off = offset + len;
                if end_off <= front.len() {
                    data.extend_from_slice(&front[offset..end_off]);
                } else if offset >= front.len() {
                    let b_start = offset - front.len();
                    data.extend_from_slice(&back[b_start..b_start + len]);
                } else {
                    let first_part = front.len() - offset;
                    data.extend_from_slice(&front[offset..]);
                    data.extend_from_slice(&back[..len - first_part]);
                }
                out.push(ReplayAudioPacket {
                    received_at: m.received_at,
                    rtp_ts: m.rtp_ts,
                    ssrc: m.ssrc,
                    data,
                });
            }
            offset += len;
        }
        out
    }
}

struct ReplaySnapshot {
    codec: Codec,
    width: u32,
    height: u32,
    extra_params: Vec<u8>,
    video: Vec<crate::mux::VideoSample>,
    audio: Vec<crate::mux::AudioSample>,
    duration_ms: u64,
}

/// Lightweight, immutable plan capturing metadata and sealed segment handles
/// so clip materialization and muxing read from disk off the spool/decode paths.
struct ReplaySnapshotPlan {
    codec: Codec,
    width: u32,
    height: u32,
    extra_params: Vec<u8>,
    av1_params: crate::decode::Av1ParamCache,
    entries: Vec<ReplayVideoEntry>,
    segments: HashMap<u64, Arc<SealedSegment>>,
    raw_audio: Vec<ReplayAudioPacket>,
}

impl ReplaySnapshotPlan {
    fn mix_call(self, transfer: Option<crate::conversation::Transfer>) -> Result<ReplaySnapshot> {
        let origin = self
            .entries
            .first()
            .context("missing replay keyframe")?
            .received_at;
        let mut snapshot = self.materialize()?;
        if let Some(transfer) = transfer {
            let until = transfer
                .cutoff()
                .saturating_duration_since(origin)
                .as_millis() as u64;
            if let Some(last) = snapshot.video.last_mut() {
                last.duration_ms = until.saturating_sub(last.pts_ms).clamp(1, 1000) as u32;
                snapshot.duration_ms = until
                    .max(last.pts_ms + u64::from(last.duration_ms))
                    .min(60000);
            }
            transfer
                .mix(origin, snapshot.duration_ms, &mut snapshot.audio)
                .context(crate::clock::tr(
                    "Could not mix clip audio",
                    "Не удалось свести звук клипа",
                ))?;
        }
        Ok(snapshot)
    }

    fn materialize(self) -> Result<ReplaySnapshot> {
        let first = self
            .entries
            .first()
            .context("replay snapshot plan had no video frames")?;
        let origin = first.received_at;
        let mut video = Vec::with_capacity(self.entries.len());
        let mut prev_pts_ms = 0u64;
        let mut prev_rtp_ts = first.rtp_ts;
        let mut prev_at = origin;
        let mut last_step_ms = 33u32;

        for (offset, entry) in self.entries.iter().enumerate() {
            let pts_ms = if offset == 0 {
                0
            } else {
                let wall_delta = entry
                    .received_at
                    .saturating_duration_since(prev_at)
                    .as_millis() as u64;
                let rtp_delta = entry.rtp_ts.wrapping_sub(prev_rtp_ts);
                let step = if rtp_delta > 0 && rtp_delta <= 450_000 {
                    let rtp_ms = (u64::from(rtp_delta) + 45) / 90;
                    if rtp_ms.abs_diff(wall_delta) <= 1000 {
                        rtp_ms.max(1)
                    } else {
                        wall_delta.max(1)
                    }
                } else {
                    wall_delta.max(1)
                };
                last_step_ms = step.clamp(16, 100) as u32;
                let elapsed = entry
                    .received_at
                    .saturating_duration_since(origin)
                    .as_millis() as u64;
                let rtp = (u64::from(entry.rtp_ts.wrapping_sub(first.rtp_ts)) + 45) / 90;
                if rtp > prev_pts_ms && rtp.abs_diff(elapsed) <= 80 {
                    rtp
                } else if prev_pts_ms.saturating_add(step).abs_diff(elapsed) > 80 {
                    elapsed.max(prev_pts_ms + 1)
                } else {
                    prev_pts_ms.saturating_add(step)
                }
            };
            prev_pts_ms = pts_ms;
            prev_rtp_ts = entry.rtp_ts;
            prev_at = entry.received_at;
            let segment = self
                .segments
                .get(&entry.seg_id)
                .context("missing sealed replay spool segment")?;
            let data = segment.read_exact_at(entry.offset, entry.len as usize)?;
            video.push(crate::mux::VideoSample {
                pts_ms,
                duration_ms: last_step_ms,
                keyframe: entry.keyframe,
                data,
            });
        }
        if let Some(last) = video.last_mut() {
            last.duration_ms = last_step_ms;
        }
        if self.codec == Codec::Av1
            && let Some(first_video) = video.first_mut()
        {
            let mut scratch = Vec::new();
            let with_seq = self
                .av1_params
                .prepend_missing(&first_video.data, &mut scratch);
            if with_seq.len() != first_video.data.len() {
                first_video.data = with_seq.to_vec();
            }
        }
        let duration_ms = prev_pts_ms.saturating_add(u64::from(last_step_ms));

        let dominant_ssrc = {
            let mut has_overlap = false;
            let mut last_by_ssrc: HashMap<u32, Instant> = HashMap::new();
            for pkt in &self.raw_audio {
                if let Some(&prev) = last_by_ssrc.get(&pkt.ssrc) {
                    let _ = prev;
                }
                for (&other_ssrc, &other_at) in &last_by_ssrc {
                    if other_ssrc != pkt.ssrc
                        && pkt.received_at.saturating_duration_since(other_at)
                            < Duration::from_millis(60)
                    {
                        has_overlap = true;
                        break;
                    }
                }
                if has_overlap {
                    break;
                }
                last_by_ssrc.insert(pkt.ssrc, pkt.received_at);
            }
            has_overlap
                .then(|| self.raw_audio.last().map(|p| p.ssrc))
                .flatten()
        };
        let mut audio_samples = Vec::with_capacity(self.raw_audio.len());
        let mut prev_audio: Option<(u32, u32, u64)> = None;
        for pkt in self.raw_audio {
            if let Some(dom) = dominant_ssrc
                && pkt.ssrc != dom
            {
                continue;
            }
            let wall_ms = pkt
                .received_at
                .saturating_duration_since(origin)
                .as_millis() as u64;
            let pts_ms = match prev_audio {
                Some((last_ssrc, last_rtp, last_ms)) if last_ssrc == pkt.ssrc => {
                    let delta_samples = pkt.rtp_ts.wrapping_sub(last_rtp);
                    if (480..=2880).contains(&delta_samples) {
                        let rtp_ms = last_ms + u64::from(delta_samples) / 48;
                        if rtp_ms.abs_diff(wall_ms) <= 120 {
                            rtp_ms
                        } else {
                            wall_ms.max(last_ms + 1)
                        }
                    } else {
                        wall_ms.max(last_ms + 1)
                    }
                }
                Some((_, _, last_ms)) => wall_ms.max(last_ms + 1),
                None => wall_ms,
            };
            if pts_ms > duration_ms.saturating_add(200) {
                continue;
            }
            prev_audio = Some((pkt.ssrc, pkt.rtp_ts, pts_ms));
            audio_samples.push(crate::mux::AudioSample {
                pts_ms,
                duration_samples: 960,
                data: pkt.data,
            });
        }

        Ok(ReplaySnapshot {
            codec: self.codec,
            width: self.width,
            height: self.height,
            extra_params: self.extra_params,
            video,
            audio: audio_samples,
            duration_ms,
        })
    }
}

struct ReplayBuffer {
    frames: VecDeque<ReplayVideoEntry>,
    bytes: usize,
    max_bytes: usize,
    segment_soft_bytes: u64,
    segment_hard_bytes: u64,
    next_seg_id: u64,
    active: Option<ActiveSegment>,
    sealed: HashMap<u64, Arc<SealedSegment>>,
    width: u32,
    height: u32,
    h264_sps: Option<Vec<u8>>,
    h264_pps: Option<Vec<u8>>,
    hevc_vps: Option<Vec<u8>>,
    hevc_sps: Option<Vec<u8>>,
    hevc_pps: Option<Vec<u8>>,
    av1_params: crate::decode::Av1ParamCache,
    last_io_warn: Option<Instant>,
}

impl Default for ReplayBuffer {
    fn default() -> Self {
        Self::with_max_bytes(REPLAY_MAX_BYTES)
    }
}

impl ReplayBuffer {
    fn with_max_bytes(max_bytes: usize) -> Self {
        Self::with_limits(
            max_bytes,
            REPLAY_SEGMENT_SOFT_BYTES,
            REPLAY_SEGMENT_HARD_BYTES,
        )
    }

    fn with_limits(max_bytes: usize, segment_soft_bytes: u64, segment_hard_bytes: u64) -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            max_bytes,
            segment_soft_bytes: segment_soft_bytes.max(1),
            segment_hard_bytes: segment_hard_bytes.max(segment_soft_bytes.max(1)),
            next_seg_id: 1,
            active: None,
            sealed: HashMap::new(),
            width: 0,
            height: 0,
            h264_sps: None,
            h264_pps: None,
            hevc_vps: None,
            hevc_sps: None,
            hevc_pps: None,
            av1_params: crate::decode::Av1ParamCache::default(),
            last_io_warn: None,
        }
    }

    #[cfg(test)]
    fn segment_count(&self) -> usize {
        self.sealed.len() + usize::from(self.active.is_some())
    }

    fn warn_spool_io(&mut self, error: &std::io::Error) {
        let now = Instant::now();
        if self
            .last_io_warn
            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(10))
        {
            self.last_io_warn = Some(now);
            tracing::warn!(%error, "replay spool temp file I/O failed");
        }
    }

    fn reset(&mut self) {
        self.frames.clear();
        self.frames.shrink_to_fit();
        self.active = None;
        self.sealed.clear();
        self.sealed.shrink_to_fit();
        self.bytes = 0;
        self.width = 0;
        self.height = 0;
        self.h264_sps = None;
        self.h264_pps = None;
        self.hevc_vps = None;
        self.hevc_sps = None;
        self.hevc_pps = None;
        self.av1_params.clear();
    }

    fn drop_segment_tail(&mut self, broken_id: u64) {
        while self.frames.back().is_some_and(|f| f.seg_id == broken_id) {
            if let Some(removed) = self.frames.pop_back() {
                self.bytes = self.bytes.saturating_sub(removed.len as usize);
            }
        }
        if self.frames.is_empty() {
            self.bytes = 0;
        }
    }

    fn gc_sealed_segments(&mut self) {
        let oldest = self.frames.front().map(|f| f.seg_id);
        self.sealed
            .retain(|&id, _| oldest.is_some_and(|min_id| id >= min_id));
    }

    fn seal_active(&mut self) -> Result<()> {
        let Some(mut active) = self.active.take() else {
            return Ok(());
        };
        let has_refs = self.frames.back().is_some_and(|f| f.seg_id == active.id)
            || self.frames.iter().any(|f| f.seg_id == active.id);
        if !has_refs {
            return Ok(());
        }
        if let Err(err) = active.writer.flush() {
            self.drop_segment_tail(active.id);
            self.warn_spool_io(&err);
            return Err(err).context("could not flush replay spool segment");
        }
        let file = match active.writer.into_inner() {
            Ok(file) => file,
            Err(err) => {
                let io_err = err.into_error();
                self.drop_segment_tail(active.id);
                self.warn_spool_io(&io_err);
                return Err(io_err).context("could not finalize replay spool segment");
            }
        };
        self.sealed.insert(
            active.id,
            Arc::new(SealedSegment {
                file: Mutex::new(file),
            }),
        );
        Ok(())
    }

    fn ensure_active_segment(&mut self, keyframe: bool) -> bool {
        let should_rotate = self.active.as_ref().is_some_and(|active| {
            (keyframe && active.len >= self.segment_soft_bytes)
                || active.len >= self.segment_hard_bytes
        });
        if should_rotate {
            let _ = self.seal_active();
        }
        if self.active.is_some() {
            return true;
        }
        let file = match open_temp_spool_file() {
            Ok(file) => file,
            Err(err) => {
                self.warn_spool_io(&err);
                return false;
            }
        };
        let id = self.next_seg_id;
        self.next_seg_id = self.next_seg_id.wrapping_add(1).max(1);
        self.active = Some(ActiveSegment {
            id,
            writer: BufWriter::with_capacity(REPLAY_SPOOL_BUF_BYTES, file),
            len: 0,
        });
        true
    }

    fn update_params(&mut self, codec: Codec, data: &[u8]) {
        match codec {
            Codec::H264 => {
                for nal in crate::mux::split_annexb_nals(data) {
                    if let Some(&hdr) = nal.first() {
                        match hdr & 0x1f {
                            7 => self.h264_sps = Some(nal.to_vec()),
                            8 => self.h264_pps = Some(nal.to_vec()),
                            _ => {}
                        }
                    }
                }
            }
            Codec::H265 => {
                for nal in crate::mux::split_annexb_nals(data) {
                    if let Some(&hdr) = nal.first() {
                        match (hdr >> 1) & 0x3f {
                            32 => self.hevc_vps = Some(nal.to_vec()),
                            33 => self.hevc_sps = Some(nal.to_vec()),
                            34 => self.hevc_pps = Some(nal.to_vec()),
                            _ => {}
                        }
                    }
                }
            }
            Codec::Av1 => {
                self.av1_params.update(data);
            }
            Codec::Vp8 => {}
        }
    }

    fn extra_params(&self, codec: Codec) -> Vec<u8> {
        let mut out = Vec::new();
        let mut push_nal = |nal: Option<&Vec<u8>>| {
            if let Some(nal) = nal {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(nal);
            }
        };
        match codec {
            Codec::H264 => {
                push_nal(self.h264_sps.as_ref());
                push_nal(self.h264_pps.as_ref());
            }
            Codec::H265 => {
                push_nal(self.hevc_vps.as_ref());
                push_nal(self.hevc_sps.as_ref());
                push_nal(self.hevc_pps.as_ref());
            }
            Codec::Vp8 | Codec::Av1 => {}
        }
        out
    }

    #[cfg(test)]
    fn push_video(
        &mut self,
        codec: Codec,
        keyframe: bool,
        received_at: Instant,
        rtp_ts: u32,
        data: &[u8],
    ) {
        self.push_video_sized(codec, 0, 0, keyframe, received_at, rtp_ts, data);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_video_sized(
        &mut self,
        codec: Codec,
        width: u32,
        height: u32,
        keyframe: bool,
        received_at: Instant,
        rtp_ts: u32,
        data: &[u8],
    ) {
        let Ok(len_u32) = u32::try_from(data.len()) else {
            return;
        };
        if data.is_empty() || data.len() > self.max_bytes {
            return;
        }
        let codec_changed = self.frames.back().is_some_and(|f| f.codec != codec);
        let size_changed = width > 0
            && height > 0
            && self.width > 0
            && self.height > 0
            && (self.width, self.height) != (width, height);
        if codec_changed || size_changed {
            self.reset();
        }
        if keyframe || (codec == Codec::Av1 && yapfast_discord::rtp::av1_has_sequence_header(data))
        {
            self.update_params(codec, data);
        }
        if !keyframe && self.frames.is_empty() {
            return;
        }
        if !self.ensure_active_segment(keyframe) {
            return;
        }
        let (seg_id, offset) = {
            let active = self.active.as_mut().unwrap();
            let offset = active.len;
            if let Err(err) = active.writer.write_all(data) {
                let broken_id = active.id;
                self.active = None;
                self.drop_segment_tail(broken_id);
                self.warn_spool_io(&err);
                return;
            }
            active.len = active.len.saturating_add(u64::from(len_u32));
            (active.id, offset)
        };
        if width > 0 && height > 0 {
            self.width = width;
            self.height = height;
        }
        self.bytes = self.bytes.saturating_add(data.len());
        self.frames.push_back(ReplayVideoEntry {
            codec,
            keyframe,
            received_at,
            rtp_ts,
            seg_id,
            offset,
            len: len_u32,
        });
        self.evict(received_at);
    }

    fn drop_oldest_gop(&mut self) -> bool {
        let Some(next_kf) = self
            .frames
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, f)| f.keyframe.then_some(idx))
        else {
            return false;
        };
        for _ in 0..next_kf {
            if let Some(removed) = self.frames.pop_front() {
                self.bytes = self.bytes.saturating_sub(removed.len as usize);
            }
        }
        true
    }

    fn has_keyframe(&self) -> bool {
        self.frames.iter().any(|f| f.keyframe)
    }

    fn evict(&mut self, newest: Instant) {
        // Time-based eviction: drop the oldest GOP only when the next keyframe
        // still preserves at least `REPLAY_WINDOW` of history.
        while self.frames.len() > 1 {
            let Some(next_kf) = self
                .frames
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(idx, f)| f.keyframe.then_some(idx))
            else {
                break;
            };
            if newest.saturating_duration_since(self.frames[next_kf].received_at) >= REPLAY_WINDOW {
                self.drop_oldest_gop();
            } else {
                break;
            }
        }
        // Hard spool cap: evict oldest GOPs first. If a single oversized GOP
        // exceeds `max_bytes` with no second keyframe yet, dropping frame 0
        // would leave only undecodable orphan P-frames forever; clear frames
        // while keeping cached codec parameter sets so the next keyframe starts
        // a clean clip immediately.
        while self.bytes > self.max_bytes && self.frames.len() > 1 {
            if !self.drop_oldest_gop() {
                self.frames.clear();
                self.bytes = 0;
                self.active = None;
                break;
            }
        }
        self.gc_sealed_segments();
    }

    #[cfg(test)]
    fn snapshot_plan(
        &mut self,
        fallback_width: u32,
        fallback_height: u32,
        audio: &ReplayAudioBuffer,
    ) -> Result<ReplaySnapshotPlan> {
        self.plan_until(fallback_width, fallback_height, audio, None)
    }

    fn plan_until(
        &mut self,
        fallback_width: u32,
        fallback_height: u32,
        audio: &ReplayAudioBuffer,
        transfer: Option<&crate::conversation::Transfer>,
    ) -> Result<ReplaySnapshotPlan> {
        let (width, height) = if self.width > 0 && self.height > 0 {
            (self.width, self.height)
        } else {
            (fallback_width, fallback_height)
        };
        if self.frames.is_empty() || width == 0 || height == 0 {
            bail!(
                "{}",
                crate::clock::tr(
                    "Not enough video buffered yet — wait a moment and try again.",
                    "Недостаточно буферизованного видео — подождите немного и попробуйте снова.",
                )
            );
        }
        // Seal the active segment into `self.sealed` so every referenced frame
        // lives in an immutable handle while remaining available to subsequent saves.
        self.seal_active()?;
        if self.frames.is_empty() {
            bail!(
                "{}",
                crate::clock::tr(
                    "Not enough video buffered yet — wait a moment and try again.",
                    "Недостаточно буферизованного видео — подождите немного и попробуйте снова.",
                )
            );
        }
        let cutoff =
            transfer.map_or_else(|| self.frames.back().unwrap().received_at, |t| t.cutoff());
        let newest = self
            .frames
            .iter()
            .rev()
            .find(|f| f.received_at <= cutoff)
            .context("no video before save")?
            .received_at;
        let target_start = cutoff
            .min(newest + Duration::from_secs(1))
            .checked_sub(REPLAY_WINDOW);
        let start_idx = target_start
            .and_then(|cutoff| {
                self.frames
                    .iter()
                    .enumerate()
                    .rev()
                    .find_map(|(idx, f)| (f.keyframe && f.received_at <= cutoff).then_some(idx))
            })
            .or_else(|| {
                self.frames
                    .iter()
                    .enumerate()
                    .find_map(|(idx, f)| f.keyframe.then_some(idx))
            });
        let Some(start_idx) = start_idx else {
            bail!(
                "{}",
                crate::clock::tr(
                    "Waiting for a video keyframe — try again in a second.",
                    "Ожидание ключевого кадра — попробуйте через секунду.",
                )
            );
        };

        let entries: Vec<ReplayVideoEntry> = self
            .frames
            .iter()
            .skip(start_idx)
            .take_while(|f| f.received_at <= cutoff)
            .copied()
            .collect();
        anyhow::ensure!(!entries.is_empty(), "no keyframe before save");
        let first = entries[0];
        let codec = first.codec;
        let origin = first.received_at;
        let mut segments = HashMap::new();
        for entry in &entries {
            if let std::collections::hash_map::Entry::Vacant(slot) = segments.entry(entry.seg_id) {
                let seg = self
                    .sealed
                    .get(&entry.seg_id)
                    .context("missing sealed replay spool segment")?;
                slot.insert(Arc::clone(seg));
            }
        }
        let mut raw_audio = audio.snapshot_window(origin, cutoff);
        if let Some(t) = transfer {
            raw_audio.retain(|pkt| t.game_at(pkt.received_at));
        }
        Ok(ReplaySnapshotPlan {
            codec,
            width,
            height,
            extra_params: self.extra_params(codec),
            av1_params: self.av1_params.clone(),
            entries,
            segments,
            raw_audio,
        })
    }

    #[cfg(test)]
    fn snapshot(
        &mut self,
        fallback_width: u32,
        fallback_height: u32,
        audio: &ReplayAudioBuffer,
    ) -> Result<ReplaySnapshot> {
        self.snapshot_plan(fallback_width, fallback_height, audio)?
            .materialize()
    }
}

fn candidate_clip_path(base: &std::path::Path, ext: &str, suffix: u32) -> PathBuf {
    let first = base.with_extension(ext);
    if suffix <= 1 {
        return first;
    }
    let parent = first
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let stem = first.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    parent.join(format!("{stem}-{suffix}.{ext}"))
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn next_clip_temp_seq() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn write_replay_clip_bytes(
    bytes: &[u8],
    ext: &str,
    duration_ms: u64,
    base_path: &std::path::Path,
    #[cfg(test)] fault: Option<std::io::ErrorKind>,
    #[cfg(test)] max_suffix: u32,
) -> Result<(PathBuf, u64)> {
    use std::io::Write;
    let first = base_path.with_extension(ext);
    let parent = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    #[cfg(test)]
    if let Some(kind) = fault {
        let err = std::io::Error::new(kind, "injected clip I/O fault");
        return Err(err).with_context(|| format!("could not write {}", first.display()));
    }
    std::fs::create_dir_all(parent)
        .with_context(|| format!("could not create {}", parent.display()))?;

    let tmp_path = loop {
        let seq = next_clip_temp_seq();
        let candidate = parent.join(format!(".yapfast-clip-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                let write_res = file.write_all(bytes).and_then(|()| file.sync_data());
                drop(file);
                if let Err(error) = write_res {
                    let _ = std::fs::remove_file(&candidate);
                    return Err(error)
                        .with_context(|| format!("could not write {}", first.display()));
                }
                break candidate;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| format!("could not write {}", first.display()));
            }
        }
    };
    let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
    #[cfg(not(test))]
    let max_suffix = 999u32;

    for n in 1..=max_suffix {
        let final_path = candidate_clip_path(base_path, ext, n);
        match std::fs::hard_link(&tmp_path, &final_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&tmp_path);
                tmp_guard.disarm();
                return Ok((final_path, duration_ms));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                // Filesystems without hard-link support (e.g. exFAT/FAT32): claim final_path exclusively.
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) {
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&final_path)
                    {
                        Ok(mut file) => {
                            let write_res = file.write_all(bytes).and_then(|()| file.sync_data());
                            drop(file);
                            if let Err(write_err) = write_res {
                                let _ = std::fs::remove_file(&final_path);
                                return Err(write_err).with_context(|| {
                                    format!("could not finalize {}", final_path.display())
                                });
                            }
                            let _ = std::fs::remove_file(&tmp_path);
                            tmp_guard.disarm();
                            return Ok((final_path, duration_ms));
                        }
                        Err(open_err) if open_err.kind() == std::io::ErrorKind::AlreadyExists => {
                            continue;
                        }
                        Err(open_err) => {
                            return Err(open_err).with_context(|| {
                                format!("could not finalize {}", final_path.display())
                            });
                        }
                    }
                }
                return Err(err)
                    .with_context(|| format!("could not finalize {}", final_path.display()));
            }
        }
    }
    anyhow::bail!(
        "{}",
        crate::clock::tr(
            "Too many clips saved at the same timestamp — try again in a second.",
            "Слишком много клипов сохранено в одну секунду — попробуйте через секунду.",
        )
    )
}

fn write_replay_clip(snapshot: ReplaySnapshot, base_path: PathBuf) -> Result<(PathBuf, u64)> {
    let input = crate::mux::MuxInput {
        codec: crate::mux::VideoCodec::from(snapshot.codec),
        width: snapshot.width,
        height: snapshot.height,
        video: &snapshot.video,
        audio_channels: 2,
        audio: &snapshot.audio,
        extra_params: (!snapshot.extra_params.is_empty()).then_some(&snapshot.extra_params),
    };
    let (ext, bytes) = crate::mux::mux_for_codec(&input)?;
    write_replay_clip_bytes(
        &bytes,
        ext,
        snapshot.duration_ms,
        &base_path,
        #[cfg(test)]
        None,
        #[cfg(test)]
        999,
    )
}

enum SpoolCommand {
    Push {
        codec: Codec,
        width: u32,
        height: u32,
        keyframe: bool,
        received_at: Instant,
        rtp_ts: u32,
        data: Vec<u8>,
        reset_first: bool,
    },
    Reset,
    SaveClip {
        fallback_width: u32,
        transfer: Option<crate::conversation::Transfer>,
        fallback_height: u32,
        path: PathBuf,
    },
    #[cfg(test)]
    Inspect(channel::Sender<(usize, usize, usize)>),
}

struct ReplaySpoolHandle {
    tx: Option<channel::SyncSender<SpoolCommand>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ReplaySpoolHandle {
    fn drop(&mut self) {
        // Closing `tx` ends the spool loop asynchronously so live video/capture
        // threads never block on disk flush/cleanup when Stream Clips is disabled.
        self.tx.take();
        let _ = self.thread.take();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayKeyframeAction {
    None,
    SoftPli,
    FirNudge,
}

struct ReplayRecorder {
    enabled: bool,
    dropped_since_keyframe: bool,
    pending_reset: bool,
    last_keyframe_at: Option<Instant>,
    frames_since_keyframe: u32,
    last_keyframe_request_at: Option<Instant>,
    keyframe_request_attempts: u8,
    keyframe_ready: Arc<AtomicBool>,
    spool: Option<ReplaySpoolHandle>,
    audio: Arc<ReplayAudioBuffer>,
    clip_tx: channel::Sender<Result<(PathBuf, u64), String>>,
    clip_rx: channel::Receiver<Result<(PathBuf, u64), String>>,
    clip_saving: Arc<AtomicBool>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    spool_enabled: Arc<AtomicBool>,
}

impl ReplayRecorder {
    fn new(enabled: bool) -> Self {
        let (clip_tx, clip_rx) = channel::channel();
        Self {
            enabled,
            dropped_since_keyframe: false,
            pending_reset: false,
            last_keyframe_at: None,
            frames_since_keyframe: 0,
            last_keyframe_request_at: None,
            keyframe_request_attempts: 0,
            keyframe_ready: Arc::new(AtomicBool::new(false)),
            spool: None,
            audio: Arc::new(ReplayAudioBuffer::new(enabled)),
            clip_tx,
            clip_rx,
            clip_saving: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            spool_enabled: Arc::new(AtomicBool::new(enabled)),
        }
    }

    fn has_keyframe(&self) -> bool {
        self.keyframe_ready.load(Ordering::Acquire)
    }

    fn poll_keyframe_action(&mut self, now: Instant) -> ReplayKeyframeAction {
        if !self.enabled {
            return ReplayKeyframeAction::None;
        }
        let missing_initial =
            self.last_keyframe_at.is_none() || self.dropped_since_keyframe || self.pending_reset;
        let lost_in_spool = !self.keyframe_ready.load(Ordering::Acquire)
            && self
                .last_keyframe_at
                .is_some_and(|at| now.saturating_duration_since(at) >= REPLAY_KEYFRAME_RETRY);
        let periodic_refresh = self.frames_since_keyframe > 0
            && self
                .last_keyframe_at
                .is_some_and(|at| now.saturating_duration_since(at) >= REPLAY_KEYFRAME_INTERVAL);
        if !missing_initial && !lost_in_spool && !periodic_refresh {
            self.keyframe_request_attempts = 0;
            return ReplayKeyframeAction::None;
        }
        let retry_wait = if self.keyframe_request_attempts >= 3 {
            REPLAY_KEYFRAME_BACKOFF
        } else {
            REPLAY_KEYFRAME_RETRY
        };
        if let Some(asked_at) = self.last_keyframe_request_at
            && now.saturating_duration_since(asked_at) < retry_wait
        {
            return ReplayKeyframeAction::None;
        }
        self.last_keyframe_request_at = Some(now);
        let attempt = self.keyframe_request_attempts;
        self.keyframe_request_attempts = attempt.saturating_add(1);
        if attempt >= 2 {
            ReplayKeyframeAction::FirNudge
        } else {
            ReplayKeyframeAction::SoftPli
        }
    }

    fn request_keyframe_now(&mut self, now: Instant) -> ReplayKeyframeAction {
        if !self.enabled || self.keyframe_ready.load(Ordering::Acquire) {
            return ReplayKeyframeAction::None;
        }
        if let Some(asked_at) = self.last_keyframe_request_at
            && now.saturating_duration_since(asked_at) < REPLAY_KEYFRAME_RETRY
        {
            return ReplayKeyframeAction::None;
        }
        self.last_keyframe_request_at = Some(now);
        let attempt = self.keyframe_request_attempts;
        self.keyframe_request_attempts = attempt.saturating_add(1);
        if attempt >= 1 {
            ReplayKeyframeAction::FirNudge
        } else {
            ReplayKeyframeAction::SoftPli
        }
    }

    fn note_video_gap(&mut self) {
        if self.enabled {
            self.dropped_since_keyframe = true;
        }
    }

    fn ensure_spool(&mut self) -> Option<&channel::SyncSender<SpoolCommand>> {
        if self.spool.is_none() {
            let (tx, rx) = channel::sync_channel::<SpoolCommand>(REPLAY_SPOOL_QUEUE_CAPACITY);
            let audio = self.audio.clone();
            let clip_tx = self.clip_tx.clone();
            let clip_saving = self.clip_saving.clone();
            let keyframe_ready = self.keyframe_ready.clone();
            let active_gen = self.generation.clone();
            let spool_enabled = self.spool_enabled.clone();
            let spawned = std::thread::Builder::new()
                .name("yapfast-replay-spool".into())
                .spawn(move || {
                    let mut buffer = ReplayBuffer::default();
                    while let Ok(cmd) = rx.recv() {
                        match cmd {
                            SpoolCommand::Push {
                                codec,
                                width,
                                height,
                                keyframe,
                                received_at,
                                rtp_ts,
                                data,
                                reset_first,
                            } => {
                                if reset_first {
                                    buffer.reset();
                                }
                                buffer.push_video_sized(
                                    codec,
                                    width,
                                    height,
                                    keyframe,
                                    received_at,
                                    rtp_ts,
                                    &data,
                                );
                                keyframe_ready.store(buffer.has_keyframe(), Ordering::Release);
                            }
                            SpoolCommand::Reset => {
                                buffer.reset();
                                keyframe_ready.store(false, Ordering::Release);
                            }
                            SpoolCommand::SaveClip {
                                transfer,
                                fallback_width,
                                fallback_height,
                                path,
                            } => {
                                let save_gen = active_gen.load(Ordering::Acquire);
                                let release_busy =
                                    |busy: &AtomicBool, gen_ref: &std::sync::atomic::AtomicU64| {
                                        if gen_ref.load(Ordering::Acquire) == save_gen {
                                            busy.store(false, Ordering::Release);
                                        }
                                    };
                                if !spool_enabled.load(Ordering::Acquire) {
                                    release_busy(&clip_saving, &active_gen);
                                    let _ = clip_tx.send(Err(crate::clock::tr(
                                        "Stream Clips was disabled while saving.",
                                        "Stream Clips был выключен во время сохранения.",
                                    )
                                    .into()));
                                    continue;
                                }
                                match buffer.plan_until(
                                    fallback_width,
                                    fallback_height,
                                    &audio,
                                    transfer.as_ref(),
                                ) {
                                    Ok(plan) => {
                                        let remux_tx = clip_tx.clone();
                                        let busy = clip_saving.clone();
                                        let gen_ref = active_gen.clone();
                                        let remux = std::thread::Builder::new()
                                            .name("yapfast-clip-remux".into())
                                            .spawn(move || {
                                                struct SaveGuard {
                                                    busy: Arc<AtomicBool>,
                                                    gen_ref: Arc<std::sync::atomic::AtomicU64>,
                                                    save_gen: u64,
                                                    tx: channel::Sender<
                                                        Result<(PathBuf, u64), String>,
                                                    >,
                                                    finished: bool,
                                                }
                                                impl Drop for SaveGuard {
                                                    fn drop(&mut self) {
                                                        if self.gen_ref.load(Ordering::Acquire)
                                                            == self.save_gen
                                                        {
                                                            self.busy
                                                                .store(false, Ordering::Release);
                                                        }
                                                        if !self.finished {
                                                            let _ = self.tx.send(Err(
                                                                "Clip save stopped unexpectedly."
                                                                    .into(),
                                                            ));
                                                        }
                                                    }
                                                }
                                                let mut guard = SaveGuard {
                                                    busy,
                                                    gen_ref,
                                                    save_gen,
                                                    tx: remux_tx.clone(),
                                                    finished: false,
                                                };
                                                let outcome = plan
                                                    .mix_call(transfer)
                                                    .and_then(|snap| write_replay_clip(snap, path))
                                                    .map_err(|e| format!("{e:#}"));
                                                guard.finished = true;
                                                let _ = remux_tx.send(outcome);
                                            });
                                        if let Err(error) = remux {
                                            release_busy(&clip_saving, &active_gen);
                                            let _ = clip_tx.send(Err(format!(
                                                "could not start clip saver: {error}"
                                            )));
                                        }
                                    }
                                    Err(error) => {
                                        release_busy(&clip_saving, &active_gen);
                                        let _ = clip_tx.send(Err(format!("{error:#}")));
                                    }
                                }
                            }
                            #[cfg(test)]
                            SpoolCommand::Inspect(reply) => {
                                let _ = reply.send((
                                    buffer.frames.len(),
                                    buffer.bytes,
                                    buffer.segment_count(),
                                ));
                            }
                        }
                    }
                });
            match spawned {
                Ok(thread) => {
                    self.spool = Some(ReplaySpoolHandle {
                        tx: Some(tx),
                        thread: Some(thread),
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "could not start replay spool thread");
                    return None;
                }
            }
        }
        self.spool.as_ref().and_then(|s| s.tx.as_ref())
    }

    #[cfg(test)]
    fn inspect_spool(&self) -> (usize, usize, usize) {
        let Some(tx) = self.spool.as_ref().and_then(|s| s.tx.as_ref()) else {
            return (0, 0, 0);
        };
        let (reply_tx, reply_rx) = channel::channel();
        if tx.send(SpoolCommand::Inspect(reply_tx)).is_err() {
            return (0, 0, 0);
        }
        reply_rx.recv().unwrap_or((0, 0, 0))
    }

    fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        self.dropped_since_keyframe = false;
        self.pending_reset = false;
        self.last_keyframe_at = None;
        self.frames_since_keyframe = 0;
        self.last_keyframe_request_at = None;
        self.keyframe_request_attempts = 0;
        self.keyframe_ready.store(false, Ordering::Release);
        self.audio.set_enabled(enabled);
        self.spool_enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.clip_saving.store(false, Ordering::Release);
            self.spool = None;
        }
    }

    fn incoming_audio_tap(&self) -> stream_audio::SoundTap {
        let buffer = self.audio.clone();
        Arc::new(move |sound: &ReceivedSound| buffer.push(sound))
    }

    fn outgoing_audio_tap(&self) -> stream_audio::OutgoingSoundTap {
        let buffer = self.audio.clone();
        Arc::new(move |opus: &[u8], rtp_ts: u32| {
            buffer.push_at(Instant::now(), 1, rtp_ts, opus);
        })
    }

    fn reset_video(&mut self) {
        self.dropped_since_keyframe = false;
        self.pending_reset = false;
        self.last_keyframe_at = None;
        self.frames_since_keyframe = 0;
        self.last_keyframe_request_at = None;
        self.keyframe_request_attempts = 0;
        self.keyframe_ready.store(false, Ordering::Release);
        if let Some(tx) = self.spool.as_ref().and_then(|s| s.tx.as_ref())
            && tx.try_send(SpoolCommand::Reset).is_err()
        {
            self.dropped_since_keyframe = true;
            self.pending_reset = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_video(
        &mut self,
        codec: Codec,
        width: u32,
        height: u32,
        keyframe: bool,
        received_at: Instant,
        rtp_ts: u32,
        data: &[u8],
    ) {
        if !self.enabled || data.is_empty() || data.len() > REPLAY_MAX_BYTES {
            return;
        }
        if (self.dropped_since_keyframe || self.pending_reset) && !keyframe {
            return;
        }
        self.push_video_owned(
            codec,
            width,
            height,
            keyframe,
            received_at,
            rtp_ts,
            data.to_vec(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_video_owned(
        &mut self,
        codec: Codec,
        width: u32,
        height: u32,
        keyframe: bool,
        received_at: Instant,
        rtp_ts: u32,
        data: Vec<u8>,
    ) {
        if !self.enabled || data.is_empty() || data.len() > REPLAY_MAX_BYTES {
            return;
        }
        if (self.dropped_since_keyframe || self.pending_reset) && !keyframe {
            return;
        }
        let reset_first = self.pending_reset;
        let Some(tx) = self.ensure_spool() else {
            self.dropped_since_keyframe = true;
            return;
        };
        match tx.try_send(SpoolCommand::Push {
            codec,
            width,
            height,
            keyframe,
            received_at,
            rtp_ts,
            data,
            reset_first,
        }) {
            Ok(()) => {
                self.dropped_since_keyframe = false;
                self.pending_reset = false;
                if keyframe {
                    self.last_keyframe_at = Some(received_at);
                    self.frames_since_keyframe = 0;
                    self.last_keyframe_request_at = None;
                    self.keyframe_request_attempts = 0;
                    // Do not set `keyframe_ready` here; the spool thread sets it
                    // only after confirmed disk storage of the keyframe.
                } else {
                    self.frames_since_keyframe = self.frames_since_keyframe.saturating_add(1);
                }
            }
            Err(channel::TrySendError::Full(_)) | Err(channel::TrySendError::Disconnected(_)) => {
                // Never block video decode/capture on disk hiccups; wait for the
                // next clean keyframe without wiping earlier valid GOPs or cached
                // codec parameter sets (unless an explicit reset was pending).
                self.dropped_since_keyframe = true;
            }
        }
    }

    fn drain_reports(&self, report: &mut dyn FnMut(Report)) {
        while let Ok(outcome) = self.clip_rx.try_recv() {
            match outcome {
                Ok((path, duration_ms)) => report(Report::ClipSaved { path, duration_ms }),
                Err(error) => report(Report::ClipFailed { error }),
            }
        }
    }

    fn save_clip(
        &self,
        fallback_width: u32,
        fallback_height: u32,
        path: PathBuf,
        report: &mut dyn FnMut(Report),
    ) {
        self.save_with_audio(fallback_width, fallback_height, path, None, report)
    }
    fn save_with_audio(
        &self,
        fallback_width: u32,
        fallback_height: u32,
        path: PathBuf,
        transfer: Option<crate::conversation::Transfer>,
        report: &mut dyn FnMut(Report),
    ) {
        if !self.enabled {
            report(Report::ClipFailed {
                error: crate::clock::tr(
                    "Enable the Stream Clips plugin in Settings → Plugins first.",
                    "Сначала включите плагин Stream Clips в Настройки → Плагины.",
                )
                .into(),
            });
            return;
        }
        if self.clip_saving.swap(true, Ordering::AcqRel) {
            report(Report::ClipFailed {
                error: crate::clock::tr(
                    "Already saving a clip — wait a moment.",
                    "Клип уже сохраняется — подождите секунду.",
                )
                .into(),
            });
            return;
        }
        let Some(tx) = self.spool.as_ref().and_then(|s| s.tx.as_ref()) else {
            self.clip_saving.store(false, Ordering::Release);
            report(Report::ClipFailed {
                error: crate::clock::tr(
                    "Not enough video buffered yet — wait a moment and try again.",
                    "Недостаточно буферизованного видео — подождите немного и попробуйте снова.",
                )
                .into(),
            });
            return;
        };
        match tx.try_send(SpoolCommand::SaveClip {
            transfer,
            fallback_width,
            fallback_height,
            path,
        }) {
            Ok(()) => {}
            Err(channel::TrySendError::Full(_)) => {
                self.clip_saving.store(false, Ordering::Release);
                report(Report::ClipFailed {
                    error: crate::clock::tr(
                        "Replay spool is busy — try again in a second.",
                        "Буфер клипов занят — попробуйте через секунду.",
                    )
                    .into(),
                });
            }
            Err(channel::TrySendError::Disconnected(_)) => {
                self.clip_saving.store(false, Ordering::Release);
                report(Report::ClipFailed {
                    error: "could not reach replay spooler".into(),
                });
            }
        }
    }
}

/// Probe a candidate independently before committing the stream to a new SSRC.
pub fn validates_layer(codec: Codec, data: &[u8]) -> bool {
    let Ok(mut decoder) = Decoder::with_threads(codec, 1) else {
        return false;
    };
    matches!(decoder.decode(data),Ok(Some(pic)) if !pic.recovered && !pic.input_pending)
}

/// Shows someone's stream: whole frames from the connection, decoded, then
/// scaled down if they don't fit, and plays its sound.
#[allow(clippy::too_many_arguments)]
fn watch(
    server: StreamServer,
    mut writer: Writer,
    (max_width, max_height): (u32, u32),
    sound: Sound,
    paused: bool,
    replay_enabled: bool,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    crate::timer::boost_media_thread_priority();
    #[cfg(feature = "test-fixtures")]
    if server.endpoint.starts_with("ws://127.0.0.1:") {
        anyhow::ensure!(
            std::env::var_os("YAPFAST_TEST_AUDIO").is_none(),
            "loopback playback requires virtual audio"
        );
        crate::audio_io::silence_audio();
    }
    let mut receiver =
        StreamReceiver::start_checked(server, crate::decode::DECODES.to_vec(), validates_layer)?;
    let mut connection = receiver.connection();
    let mut layer = None;
    receiver.track_decoded();
    receiver.set_paused(paused);
    let mut replay = ReplayRecorder::new(replay_enabled);
    let audio_tap = replay.incoming_audio_tap();
    let _player = receiver.take_sounds().and_then(|sounds| {
        stream_audio::Player::start_with_tap(
            sounds,
            sound.speakers,
            sound.hearing.clone(),
            sound.volume.clone(),
            Some(audio_tap),
        )
        .inspect_err(|error| tracing::warn!(error = format!("{error:#}"), "watching without sound"))
        .ok()
    });
    let mut decoder: Option<Decoder> = None;
    let mut needs_flush = false;
    let mut submitted_meta: VecDeque<FrameMeta> = VecDeque::with_capacity(MAX_SUBMITTED_META);
    let mut in_flight = 0u32;
    let mut last_keyframe_gen = 0u64;
    let mut last_feed_at = Instant::now();
    let mut last_params: Option<Vec<u8>> = None;
    let mut h264_params = crate::decode::H264ParamCache::default();
    let mut h264_param_buf: Vec<u8> = Vec::new();
    let mut hevc_params = crate::decode::HevcParamCache::default();
    let mut hevc_param_buf: Vec<u8> = Vec::new();
    let mut av1_params = crate::decode::Av1ParamCache::default();
    let mut av1_param_buf: Vec<u8> = Vec::new();
    let mut waiting = true;
    let mut eagain_count = 0u64;
    let mut rasl_skipped = 0u64;
    let mut decode_us_samples: Vec<u32> = Vec::with_capacity(300);
    let started = Instant::now();
    let mut measured = started;
    let mut stall = WatchStallMonitor::new(started, receiver.telemetry());
    stall.set_paused(paused, receiver.telemetry());
    let mut input = 0u64;
    let mut last_codec: Option<Codec> = None;
    let initial_taken = writer.taken_frames();
    let mut paused_remote = paused;
    let mut state = WatchState {
        max_width,
        max_height,
        decoder_has_picture: false,
        decoder_needs_h264_params: false,
        decoder_needs_hevc_params: false,
        decoder_needs_av1_params: false,
        consecutive_failures: 0,
        frames_fed_since_picture: 0,
        recovered_count: 0,
        recovered_escalator: RecoveredEscalator::default(),
        soft_pli_count: 0,
        fir_nudge_count: 0,
        hard_pli_count: 0,
        failures: 0,
        corrupt_count: 0,
        flush_count: 0,
        shown: false,
        reconnecting_reported: false,
        awaiting_post_reconnect_picture: false,
        started,
        last_picture: started,
        max_picture_gap: Duration::ZERO,
        last_picture_at: None,
        last_decoded_at: None,
        pacer: PlayoutPacer::new(),
        last_taken_frames: initial_taken,
        last_taken_at: started,
        decoded_total: 0,
        published: 0,
        publish_errors: 0,
        stats_at: started,
        stats_decoded: 0,
        stats_frames: 0,
        stats_bytes: 0,
        stats_taken_base: initial_taken,
        last_width: 0,
        last_height: 0,
        last_codec: None,
        hidden_since: None,
        hidden_frame: None,
        retry_hidden: None,
        scratch: Vec::new(),
    };
    let _watch_waker = {
        #[cfg(windows)]
        {
            let waker = receiver.wake_handle();
            writer.spawn_watch_waker(move || waker.wake())
        }
        #[cfg(not(windows))]
        {
            None::<()>
        }
    };
    while !stop.load(Ordering::Relaxed) {
        replay.drain_reports(report);
        while let Ok(control) = sound.controls.try_recv() {
            match control {
                Control::Hear(hearing) => sound.hearing.store(hearing, Ordering::Relaxed),
                Control::Volume(volume) => sound.volume.set(volume),
                Control::StreamPaused(paused) => {
                    paused_remote = paused;
                    receiver.set_paused(paused);
                    stall.set_paused(paused, receiver.telemetry());
                }
                Control::ReplaySound(on) => replay.audio.select(on),
                Control::ReplayEnabled(enabled) => {
                    replay.set_enabled(enabled);
                    if enabled {
                        replay.last_keyframe_request_at = None;
                        replay.keyframe_request_attempts = 0;
                    }
                }
                Control::Conversation { path, audio } => {
                    if replay.enabled && !replay.has_keyframe() && !paused_remote && !waiting {
                        match replay.request_keyframe_now(Instant::now()) {
                            ReplayKeyframeAction::SoftPli => {
                                state.soft_pli_count += 1;
                                receiver.request_soft_keyframe_for(last_keyframe_gen);
                            }
                            ReplayKeyframeAction::FirNudge => {
                                state.fir_nudge_count += 1;
                                receiver.request_fir_nudge_for(last_keyframe_gen);
                            }
                            ReplayKeyframeAction::None => {}
                        }
                    }
                    replay.save_with_audio(
                        state.last_width,
                        state.last_height,
                        path,
                        Some(audio),
                        report,
                    );
                }
                Control::SaveClip { path } => {
                    if replay.enabled && !replay.has_keyframe() && !paused_remote && !waiting {
                        match replay.request_keyframe_now(Instant::now()) {
                            ReplayKeyframeAction::SoftPli => {
                                state.soft_pli_count += 1;
                                receiver.request_soft_keyframe_for(last_keyframe_gen);
                            }
                            ReplayKeyframeAction::FirNudge => {
                                state.fir_nudge_count += 1;
                                receiver.request_fir_nudge_for(last_keyframe_gen);
                            }
                            ReplayKeyframeAction::None => {}
                        }
                    }
                    replay.save_clip(state.last_width, state.last_height, path, report);
                }
                _ => {}
            }
        }
        let now = Instant::now();
        if !paused_remote && !waiting && state.decoder_has_picture {
            match replay.poll_keyframe_action(now) {
                ReplayKeyframeAction::None => {}
                ReplayKeyframeAction::SoftPli => {
                    state.soft_pli_count += 1;
                    receiver.request_soft_keyframe_for(last_keyframe_gen);
                }
                ReplayKeyframeAction::FirNudge => {
                    state.fir_nudge_count += 1;
                    receiver.request_fir_nudge_for(last_keyframe_gen);
                }
            }
        }
        if receiver.connection() != connection {
            connection = receiver.connection();
            layer = None;
            state.begin_reconnect();
            decoder = None;
            state.last_width = 0;
            state.last_height = 0;
            submitted_meta.clear();
            in_flight = 0;
            waiting = true;
            if state.shown && !state.reconnecting_reported {
                state.reconnecting_reported = true;
                report(Report::WatchReconnecting);
            }
        }
        // Immediately republish the latest valid picture captured while hidden
        // when the UI resumes visibility, without waiting for a new RTP packet.
        state.republish_hidden_if_requested(&mut writer, report);
        let link = receiver.link();
        let transport_now = receiver.transport_stats();
        state.maybe_report_stats(
            now,
            &writer,
            &link,
            paused_remote,
            waiting,
            input,
            transport_now.given_up,
            receiver.pending_frames() as u32,
            report,
        );
        let telemetry = receiver.telemetry();
        match stall.poll(now, state.shown, state.frames_fed_since_picture, telemetry) {
            Some(StallAction::RequestKeyframe) => {
                let soft_nudge = state.shown && !waiting && state.frames_fed_since_picture == 0;
                tracing::info!(
                    target: "yapfast_stream",
                    frames_fed = state.frames_fed_since_picture,
                    video_pkts = telemetry.0,
                    audio_pkts = telemetry.1,
                    errors = telemetry.2,
                    soft_nudge,
                    "watched stream video stalled (stage 1); requesting keyframe"
                );
                if soft_nudge {
                    receiver.request_soft_keyframe_for(last_keyframe_gen);
                } else {
                    receiver.request_keyframe();
                }
            }
            Some(StallAction::ResetPipeline) => {
                tracing::warn!(
                    target: "yapfast_stream",
                    frames_fed = state.frames_fed_since_picture,
                    codec = ?decoder.as_ref().map(|d| d.codec()),
                    "watched stream video stalled (stage 2); resetting RTP pipeline"
                );
                // Preserve parameter sets when the decoder was starved of input,
                // otherwise recreate it cleanly.
                if state.frames_fed_since_picture > 0 {
                    decoder = None;
                    state.decoder_needs_h264_params = true;
                    state.decoder_needs_hevc_params = true;
                    state.decoder_needs_av1_params = true;
                    last_params = None;
                    needs_flush = false;
                } else if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                    state.flush_count += 1;
                    needs_flush = false;
                }
                submitted_meta.clear();
                in_flight = 0;
                state.pacer.reset();
                state.recovered_escalator.reset();
                state.decoder_has_picture = false;
                waiting = true;
                state.frames_fed_since_picture = 0;
                state.hard_pli_count += 1;
                receiver.reset_video_pipeline();
            }
            Some(StallAction::ReconnectWatch) => {
                tracing::warn!(
                    target: "yapfast_stream",
                    video_pkts = telemetry.0,
                    audio_pkts = telemetry.1,
                    errors = telemetry.2,
                    "watched stream video froze with active media (stage 3); requesting watch reconnect"
                );
                report(Report::ReconnectWatch {
                    reason: "Video stream stalled without producing frames".into(),
                });
                return Ok(());
            }
            None => {}
        }
        if measured.elapsed() >= Duration::from_secs(5) {
            let (avg_decode_ms, p95_decode_ms) = if decode_us_samples.is_empty() {
                (0.0f32, 0.0f32)
            } else {
                let sum: u64 = decode_us_samples.iter().map(|&us| u64::from(us)).sum();
                let avg = (sum as f32 / decode_us_samples.len() as f32) / 1000.0;
                decode_us_samples.sort_unstable();
                let p95_idx = ((decode_us_samples.len() - 1) * 95) / 100;
                let p95 = decode_us_samples[p95_idx] as f32 / 1000.0;
                decode_us_samples.clear();
                (avg, p95)
            };
            let transport = receiver.transport_stats();
            let (video_rx_gap_ms, audio_rx_gap_ms) = receiver.take_receive_gaps_ms();
            let picture_gap_ms = std::mem::take(&mut state.max_picture_gap).as_millis() as u64;
            tracing::info!(
                elapsed_ms = state.started.elapsed().as_millis() as u64,
                input,
                published = state.published,
                taken = writer.taken_frames(),
                overwritten = writer.overwritten_frames(),
                failures = state.failures,
                eagain = eagain_count,
                corrupt = state.corrupt_count,
                recovered = state.recovered_count,
                rasl_skipped,
                flushes = state.flush_count,
                soft_plis = state.soft_pli_count,
                fir_nudges = state.fir_nudge_count,
                hard_plis = state.hard_pli_count,
                in_flight,
                q = receiver.pending_frames(),
                buf_ms = state.pacer.current_delay_ms(),
                buf_target_ms = state.pacer.target_delay_ms(),
                video_rx_gap_ms,
                audio_rx_gap_ms,
                picture_gap_ms,
                rtx_rec = transport.recovered,
                rtx_lost = transport.given_up,
                rtx_late = transport.late,
                nacks = transport.asked,
                rtt_ms = transport.rtt_ms,
                jitter_ms = transport.jitter_ms,
                avg_decode_ms = format_args!("{avg_decode_ms:.2}"),
                p95_decode_ms = format_args!("{p95_decode_ms:.2}"),
                waiting,
                codec = ?decoder.as_ref().map(|decoder| decoder.codec()),
                "stream decoder status"
            );
            measured = Instant::now();
        }
        match receiver.link() {
            Link::Connecting if state.shown && !state.reconnecting_reported => {
                state.reconnecting_reported = true;
                state.awaiting_post_reconnect_picture = true;
                report(Report::WatchReconnecting);
            }
            Link::Connected if state.reconnecting_reported => {
                // Keep `awaiting_post_reconnect_picture` active until an actual
                // post-reconnect video picture is decoded and published; transport
                // reconnect alone does not guarantee restored video.
                state.awaiting_post_reconnect_picture = true;
            }
            Link::Ended(reason) => {
                report(Report::ReconnectWatch { reason });
                return Ok(());
            }
            _ => {}
        }
        if writer.watch_refresh_pending() {
            continue;
        }
        // Publishing the previous picture can already have spent the entire
        // drain interval. Count it once, from submission to the decoder.
        let drain_after = Duration::from_millis(20);
        let rx_timeout =
            if in_flight > 0 && decoder.as_ref().is_some_and(Decoder::is_frame_threaded) {
                drain_after.saturating_sub(last_feed_at.elapsed())
            } else {
                Duration::from_millis(50)
            };
        let rx_started = Instant::now();
        let Some(frame) = receiver.next(rx_timeout) else {
            // When a static screen pauses new packets, synchronously drain any
            // in-flight frame-threaded pictures without flushing DPB references.
            if in_flight > 0
                && last_feed_at.elapsed() >= drain_after
                && let Some(dec) = decoder.as_mut()
                && dec.is_frame_threaded()
            {
                let dec_codec = dec.codec();
                let mut drain_error: Option<anyhow::Error> = None;
                loop {
                    let drain_started = Instant::now();
                    match dec.receive_sync() {
                        Ok(Some(picture)) => {
                            let drain_us = drain_started
                                .elapsed()
                                .as_micros()
                                .min(u128::from(u32::MAX))
                                as u32;
                            let meta = submitted_meta.pop_front();
                            state.publish(
                                picture,
                                dec_codec,
                                meta,
                                rx_started.elapsed().as_micros() as u64,
                                drain_us,
                                &mut receiver,
                                &mut writer,
                                &mut stall,
                                stop,
                                report,
                            );
                        }
                        Ok(None) => {
                            submitted_meta.clear();
                            in_flight = 0;
                            break;
                        }
                        Err(error) => {
                            submitted_meta.clear();
                            in_flight = 0;
                            drain_error = Some(error);
                            break;
                        }
                    }
                }
                if let Some(error) = drain_error {
                    if crate::decode::is_corrupt_frame(&error) {
                        state.corrupt_count += 1;
                    }
                    if crate::decode::is_unsupported_format(&error) {
                        state.failures += 1;
                        decoder = None;
                        state.pacer.reset();
                        state.recovered_escalator.reset();
                        state.decoder_has_picture = false;
                        state.decoder_needs_h264_params = false;
                        state.decoder_needs_hevc_params = false;
                        state.decoder_needs_av1_params = false;
                        last_params = None;
                        h264_params.clear();
                        hevc_params.clear();
                        av1_params.clear();
                        needs_flush = false;
                        waiting = true;
                        receiver.reject_codec();
                    } else {
                        state.failures += 1;
                        state.consecutive_failures += 1;
                        if allows_soft_pli_on_decode_error(dec_codec)
                            && state.decoder_has_picture
                            && state.consecutive_failures <= 2
                        {
                            state.soft_pli_count += 1;
                            receiver.request_soft_keyframe_for(last_keyframe_gen);
                        } else {
                            waiting = true;
                            needs_flush = true;
                            state.pacer.reset();
                            state.recovered_escalator.reset();
                            if state.consecutive_failures >= 4
                                || (!state.decoder_has_picture && dec_codec != Codec::H264)
                            {
                                decoder = None;
                                state.decoder_has_picture = false;
                                state.decoder_needs_h264_params = dec_codec == Codec::H264;
                                state.decoder_needs_hevc_params = dec_codec == Codec::H265;
                                state.decoder_needs_av1_params = dec_codec == Codec::Av1;
                                last_params = None;
                                needs_flush = false;
                            } else if let Some(dec) = decoder.as_mut() {
                                dec.flush();
                                state.flush_count += 1;
                                needs_flush = false;
                            }
                            state.hard_pli_count += 1;
                            receiver.request_keyframe();
                        }
                    }
                }
            }
            continue;
        };
        if frame.connection != connection || receiver.connection() != connection {
            continue;
        }
        if layer != Some(frame.ssrc) {
            if !frame.keyframe {
                continue;
            }
            layer = Some(frame.ssrc);
            decoder = None;
            h264_params.clear();
            hevc_params.clear();
            av1_params.clear();
            state.hidden_frame = None;
        }
        let wait_rx_us = rx_started.elapsed().as_micros() as u64;
        state.stats_bytes = state.stats_bytes.saturating_add(frame.data.len() as u64);
        let codec_changed = decoder
            .as_ref()
            .is_none_or(|decoder| decoder.codec() != frame.codec);
        if (waiting || codec_changed) && !frame.keyframe {
            continue;
        }
        if codec_changed {
            let switched_kind = last_codec.is_some_and(|prev| prev != frame.codec);
            decoder = Some(Decoder::for_stream(frame.codec)?);
            submitted_meta.clear();
            state.decoder_has_picture = false;
            needs_flush = false;
            last_params = None;
            state.pacer.reset();
            state.recovered_escalator.reset();
            if switched_kind || frame.codec != Codec::H264 {
                h264_params.clear();
                state.decoder_needs_h264_params = false;
            }
            if switched_kind || frame.codec != Codec::H265 {
                hevc_params.clear();
                state.decoder_needs_hevc_params = false;
            }
            if switched_kind || frame.codec != Codec::Av1 {
                av1_params.clear();
                state.decoder_needs_av1_params = false;
            }
        }
        last_codec = Some(frame.codec);
        let mut av1_seq_changed = false;
        let mut params_changed = false;
        if frame.codec == Codec::Av1
            && (frame.keyframe || yapfast_discord::rtp::av1_has_sequence_header(&frame.data))
        {
            if av1_params.update(&frame.data) {
                needs_flush = true;
                av1_seq_changed = true;
                params_changed = true;
            }
        } else if frame.keyframe {
            if frame.codec == Codec::H264 {
                if h264_params.update(&frame.data) {
                    needs_flush = true;
                    params_changed = true;
                }
            } else if frame.codec == Codec::H265 {
                if hevc_params.update(&frame.data) {
                    needs_flush = true;
                    params_changed = true;
                }
            } else if let Some(params) =
                crate::decode::extract_stream_params(frame.codec, &frame.data)
                && last_params.as_deref() != Some(params.as_slice())
            {
                if last_params.is_some() {
                    needs_flush = true;
                    params_changed = true;
                }
                last_params = Some(params);
            }
        }
        if needs_flush && (frame.keyframe || av1_seq_changed) {
            if let Some(dec) = decoder.as_mut() {
                dec.flush();
                state.flush_count += 1;
            }
            submitted_meta.clear();
            needs_flush = false;
        }
        waiting = false;
        last_keyframe_gen = frame.keyframe_gen;
        input += 1;
        last_feed_at = Instant::now();
        state.frames_fed_since_picture = state.frames_fed_since_picture.saturating_add(1);
        let used_param_buf = if frame.keyframe
            && ((frame.codec == Codec::H264
                && (state.decoder_needs_h264_params
                    || (replay.enabled && (!replay.has_keyframe() || params_changed))))
                || (frame.codec == Codec::H265
                    && (state.decoder_needs_hevc_params
                        || (replay.enabled && (!replay.has_keyframe() || params_changed))))
                || (frame.codec == Codec::Av1
                    && (state.decoder_needs_av1_params
                        || (replay.enabled && (!replay.has_keyframe() || params_changed)))))
        {
            match frame.codec {
                Codec::H264 => {
                    let slice = h264_params.prepend_missing(&frame.data, &mut h264_param_buf);
                    slice.as_ptr() != frame.data.as_ptr()
                }
                Codec::H265 => {
                    let slice = hevc_params.prepend_missing(&frame.data, &mut hevc_param_buf);
                    slice.as_ptr() != frame.data.as_ptr()
                }
                Codec::Av1 => {
                    let slice = av1_params.prepend_missing(&frame.data, &mut av1_param_buf);
                    slice.as_ptr() != frame.data.as_ptr()
                }
                Codec::Vp8 => false,
            }
        } else {
            false
        };
        let decode_input: &[u8] = if used_param_buf {
            match frame.codec {
                Codec::H264 => h264_param_buf.as_slice(),
                Codec::H265 => hevc_param_buf.as_slice(),
                Codec::Av1 => av1_param_buf.as_slice(),
                Codec::Vp8 => frame.data.as_slice(),
            }
        } else {
            frame.data.as_slice()
        };
        let incoming_meta = FrameMeta {
            timestamp: frame.timestamp,
            received_at: frame.received_at,
            keyframe: frame.keyframe,
            keyframe_gen: frame.keyframe_gen,
        };
        let mut attempts = 0u8;
        let mut decode_error = None;
        let mut corrupt_counted = false;
        loop {
            attempts += 1;
            let decode_started = Instant::now();
            let dec = decoder.as_mut().unwrap();
            let decode_result = dec.decode(decode_input);
            let decode_us = decode_started
                .elapsed()
                .as_micros()
                .min(u128::from(u32::MAX)) as u32;
            if decode_us_samples.len() < 300 {
                decode_us_samples.push(decode_us);
            }
            match decode_result {
                Ok(Some(picture)) => {
                    let retry_input = picture.input_pending;
                    if !retry_input {
                        push_submitted_meta(&mut submitted_meta, incoming_meta);
                    }
                    let meta = submitted_meta.pop_front().or(if retry_input {
                        None
                    } else {
                        Some(incoming_meta)
                    });
                    in_flight = submitted_meta.len() as u32;
                    state.publish(
                        picture,
                        frame.codec,
                        meta,
                        if attempts == 1 { wait_rx_us } else { 0 },
                        decode_us,
                        &mut receiver,
                        &mut writer,
                        &mut stall,
                        stop,
                        report,
                    );
                    // Drain any additional buffered frames without discarding them or swallowing errors.
                    loop {
                        match dec.receive() {
                            Ok(Some(extra)) => {
                                let extra_meta = submitted_meta.pop_front();
                                in_flight = submitted_meta.len() as u32;
                                state.publish(
                                    extra,
                                    frame.codec,
                                    extra_meta,
                                    0,
                                    0,
                                    &mut receiver,
                                    &mut writer,
                                    &mut stall,
                                    stop,
                                    report,
                                );
                            }
                            Ok(None) => break,
                            Err(error) => {
                                submitted_meta.pop_front();
                                in_flight = submitted_meta.len() as u32;
                                if crate::decode::is_corrupt_frame(&error)
                                    && retry_input
                                    && frame.keyframe
                                    && attempts < 8
                                {
                                    state.corrupt_count += 1;
                                    corrupt_counted = true;
                                    dec.flush();
                                    state.flush_count += 1;
                                    submitted_meta.clear();
                                    in_flight = 0;
                                    state.pacer.reset();
                                    state.recovered_escalator.reset();
                                    break;
                                }
                                decode_error = Some(error);
                                break;
                            }
                        }
                    }
                    if decode_error.is_some() {
                        break;
                    }
                    if retry_input && attempts < 8 {
                        continue;
                    }
                    break;
                }
                Ok(None) => {
                    eagain_count += 1;
                    push_submitted_meta(&mut submitted_meta, incoming_meta);
                    in_flight = submitted_meta.len() as u32;
                    // On the very first keyframe of a frame-threaded decoder, drain
                    // synchronously so the picture displays immediately (or unsupported
                    // formats fail fast) with DPB intact.
                    if !state.shown && dec.is_frame_threaded() {
                        let sync_started = Instant::now();
                        loop {
                            match dec.receive_sync() {
                                Ok(Some(picture)) => {
                                    let sync_us = sync_started
                                        .elapsed()
                                        .as_micros()
                                        .min(u128::from(u32::MAX))
                                        as u32;
                                    let meta = submitted_meta.pop_front().or(Some(incoming_meta));
                                    state.publish(
                                        picture,
                                        frame.codec,
                                        meta,
                                        wait_rx_us,
                                        decode_us.saturating_add(sync_us),
                                        &mut receiver,
                                        &mut writer,
                                        &mut stall,
                                        stop,
                                        report,
                                    );
                                }
                                Ok(None) => {
                                    submitted_meta.clear();
                                    in_flight = 0;
                                    break;
                                }
                                Err(error) => {
                                    submitted_meta.clear();
                                    in_flight = 0;
                                    decode_error = Some(error);
                                    break;
                                }
                            }
                        }
                    }
                    break;
                }
                Err(error) => {
                    let is_corrupt = crate::decode::is_corrupt_frame(&error);
                    let input_pending = crate::decode::corrupt_frame_input_pending(&error);
                    in_flight = reconcile_submitted_meta_on_decode_error(
                        &mut submitted_meta,
                        incoming_meta,
                        is_corrupt,
                        input_pending,
                    );
                    if is_corrupt && input_pending && frame.keyframe && attempts < 8 {
                        state.corrupt_count += 1;
                        corrupt_counted = true;
                        dec.flush();
                        state.flush_count += 1;
                        submitted_meta.clear();
                        state.pacer.reset();
                        state.recovered_escalator.reset();
                        continue;
                    }
                    decode_error = Some(error);
                    break;
                }
            }
        }
        let param_owned = if used_param_buf {
            match frame.codec {
                Codec::H264 => Some(std::mem::take(&mut h264_param_buf)),
                Codec::H265 => Some(std::mem::take(&mut hevc_param_buf)),
                Codec::Av1 => Some(std::mem::take(&mut av1_param_buf)),
                Codec::Vp8 => None,
            }
        } else {
            None
        };
        if let Some(error) = decode_error {
            let is_corrupt = crate::decode::is_corrupt_frame(&error);
            if is_corrupt && !corrupt_counted {
                state.corrupt_count += 1;
            }
            if crate::decode::is_unsupported_format(&error) {
                state.failures += 1;
                decoder = None;
                submitted_meta.clear();
                in_flight = 0;
                state.pacer.reset();
                state.recovered_escalator.reset();
                state.decoder_has_picture = false;
                state.decoder_needs_h264_params = false;
                state.decoder_needs_hevc_params = false;
                state.decoder_needs_av1_params = false;
                last_params = None;
                h264_params.clear();
                hevc_params.clear();
                av1_params.clear();
                needs_flush = false;
                waiting = true;
                receiver.reject_codec();
                continue;
            }
            // Non-reference H264 temporal slices (nal_ref_idc == 0) and
            // open-GOP H265 RASL/non-ref slices cannot damage future
            // reference pictures; skip cleanly without flushing or stalling.
            if state.decoder_has_picture
                && !frame.keyframe
                && ((frame.codec == Codec::H264
                    && yapfast_discord::rtp::h264_non_ref_slice(&frame.data))
                    || (frame.codec == Codec::H265
                        && yapfast_discord::rtp::h265_non_ref_or_rasl(&frame.data)))
            {
                rasl_skipped += 1;
                continue;
            }
            state.failures += 1;
            state.consecutive_failures += 1;
            // The first of a run, and then now and again.
            if state.failures == 1 || state.failures.is_multiple_of(100) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    failures = state.failures,
                    corrupt = is_corrupt,
                    keyframe = frame.keyframe,
                    size = frame.data.len(),
                    "a stream frame didn't decode"
                );
            }
            // Only skip flushing on non-corrupt transient glitches; a corrupt or
            // missing-reference reference slice has poisoned the DPB and must flush
            // and wait for a clean IDR while holding the last clean picture on screen.
            if !is_corrupt
                && allows_soft_pli_on_decode_error(frame.codec)
                && state.decoder_has_picture
                && state.consecutive_failures <= 2
            {
                state.soft_pli_count += 1;
                replay.note_video_gap();
                receiver.request_soft_keyframe_for(frame.keyframe_gen);
                continue;
            }
            // Hold the last clean picture on screen and flush stale references
            // until a fresh keyframe arrives via immediate PLI+FIR.
            waiting = true;
            needs_flush = true;
            submitted_meta.clear();
            state.pacer.reset();
            state.recovered_escalator.reset();
            if state.consecutive_failures >= 4
                || (!state.decoder_has_picture && frame.codec != Codec::H264)
            {
                decoder = None;
                in_flight = 0;
                state.decoder_has_picture = false;
                state.decoder_needs_h264_params = frame.codec == Codec::H264;
                state.decoder_needs_hevc_params = frame.codec == Codec::H265;
                state.decoder_needs_av1_params = frame.codec == Codec::Av1;
                last_params = None;
                needs_flush = false;
            } else if let Some(dec) = decoder.as_mut() {
                dec.flush();
                in_flight = 0;
                state.flush_count += 1;
                needs_flush = false;
            }
            state.hard_pli_count += 1;
            replay.note_video_gap();
            receiver.request_keyframe();
            continue;
        }
        if params_changed && frame.keyframe {
            replay.reset_video();
        }
        let replay_data = param_owned.unwrap_or(frame.data);
        let _ = av1_seq_changed;
        // Pass 0, 0: decoded dims lag incoming RTP packets, so simulcast switches must not reset on trailing P-frames.
        replay.push_video_owned(
            frame.codec,
            0,
            0,
            frame.keyframe,
            frame.received_at,
            frame.timestamp,
            replay_data,
        );
    }
    Ok(())
}

/// Sleeps until the next frame is due, or returns false once told to stop.
/// A late capture can run now, then resumes the original cadence. An old
/// deadline must not trigger a burst of extra requests to the capturer.
#[cfg(test)]
fn next_capture_index(frame: u64, elapsed: Duration, fps: u32) -> u64 {
    let elapsed_frames = elapsed.as_nanos() * u128::from(fps) / Duration::from_secs(1).as_nanos();
    frame
        .max(u64::try_from(elapsed_frames).unwrap_or(u64::MAX))
        .saturating_add(1)
}

fn test_pattern(
    mut sink: Sink,
    width: u32,
    height: u32,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    let (width, height) = (width.min(640), height.min(360));
    let mut reported = None;
    let mut clock = effects::Cadence::default();
    let mut frame = 0u64;
    let mut rgba = vec![0; (width * height * 4) as usize];
    let mut picture = I420Buffer::new(width, height);
    while !stop.load(Ordering::Relaxed) {
        let _ = sink.check(report)?;
        if !clock.ready(sink.fps) {
            continue;
        }
        let size = sink.filter.size(width, height);
        if reported != Some(size) {
            reported = Some(size);
            report(Report::Sharing {
                width: size.0,
                height: size.1,
            });
        }
        let shift = (frame * 4) as u32;
        for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
            let (x, y) = (index as u32 % width, index as u32 / width);
            let bar = ((x + shift) * 8 / width) % 8;
            let level = 255 - (y * 128 / height) as u8;
            let on = |bit: u32| if bar & bit != 0 { level } else { 32 };
            pixel.copy_from_slice(&[on(4), on(2), on(1), 255]);
        }
        let (y_stride, u_stride, v_stride) = picture.strides();
        let (y, u, v) = picture.data_mut();
        // libyuv names formats by their order in a little-endian word: its
        // ABGR is R, G, B, A in memory.
        yuv_helper::abgr_to_i420(
            &rgba,
            width * 4,
            y,
            y_stride,
            u,
            u_stride,
            v,
            v_stride,
            width as i32,
            height as i32,
        );
        sink.frame(&picture)?;
        // Colour bars are all it shares.
        let _switch = sink.check(report)?;
        frame += 1;
    }
    Ok(())
}

/// The largest frame shared at `resolution`; screens of another shape fit
/// inside it.
fn bounds(resolution: Resolution) -> (u32, u32) {
    match resolution {
        Resolution::P720 => (1280, 720),
        Resolution::P1080 => (SHARE_WIDTH, SHARE_HEIGHT),
        Resolution::Source => (3840, 2160),
    }
}

/// The size `width` by `height` takes when scaled down to fit `max_width`
/// by `max_height`, keeping its shape. Codecs want even sizes.
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale = f64::min(
        1.0,
        f64::min(
            f64::from(max_width) / f64::from(width.max(1)),
            f64::from(max_height) / f64::from(height.max(1)),
        ),
    );
    let even = |value: f64| ((value as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// Borrows an `I420Buffer`'s planes for scaling and preview packing.
fn as_i420(picture: &I420Buffer) -> crate::picture::I420<'_> {
    let (y, u, v) = picture.data();
    let (y_stride, u_stride, v_stride) = picture.strides();
    crate::picture::I420 {
        width: picture.width(),
        height: picture.height(),
        y,
        u,
        v,
        strides: [y_stride, u_stride, v_stride],
        color: crate::picture::ColorInfo::default(),
    }
}

/// Scales `source` into `target`, reusing `target`'s allocation across frames of equal size.
fn scale_i420_into<'a>(
    source: &'a mut I420Buffer,
    target: &'a mut Option<I420Buffer>,
    width: u32,
    height: u32,
) -> &'a mut I420Buffer {
    if (source.width(), source.height()) == (width, height) {
        return source;
    }
    if target
        .as_ref()
        .is_none_or(|buffer| (buffer.width(), buffer.height()) != (width, height))
    {
        *target = Some(I420Buffer::new(width, height));
    }
    let src = as_i420(source);
    let scaled = target.as_mut().expect("allocated above");
    let (y_stride, u_stride, v_stride) = scaled.strides();
    let (dst_y, dst_u, dst_v) = scaled.data_mut();
    src.scale_into(
        dst_y,
        dst_u,
        dst_v,
        [y_stride, u_stride, v_stride],
        width,
        height,
    );
    scaled
}

// libwebrtc asks the screen sharing portal over D-Bus through GIO, but
// webrtc-sys only compiles against its headers.
#[cfg(target_os = "linux")]
#[link(name = "gio-2.0")]
#[link(name = "gobject-2.0")]
#[link(name = "glib-2.0")]
unsafe extern "C" {
    fn g_main_context_iteration(
        context: *mut std::ffi::c_void,
        may_block: std::ffi::c_int,
    ) -> std::ffi::c_int;
}

/// Runs what's due on GLib's main context. The portal's D-Bus replies arrive
/// there, and nothing else runs it in this process: without this the
/// dialog never opens.
fn run_glib() {
    #[cfg(target_os = "linux")]
    // SAFETY: the default context; only the capture thread iterates it.
    while unsafe { g_main_context_iteration(std::ptr::null_mut(), 0) } != 0 {}
}

#[derive(Default)]
struct Captured {
    size: Option<(u32, u32)>,
    converted: Option<I420Buffer>,
    scaled: Option<I420Buffer>,
    /// Capture stopped for good, or a frame couldn't be sent.
    failed: Option<String>,
}

impl Captured {
    /// A static desktop may return no new frame when the preview is reopened.
    /// Reuse the last converted or scaled picture without making another copy.
    fn last_desktop_picture(&self) -> Option<&I420Buffer> {
        let size = self.size?;
        let converted = self.converted.as_ref()?;
        if (converted.width(), converted.height()) == size {
            Some(converted)
        } else {
            self.scaled.as_ref()
        }
    }
}

fn capture_screen(
    source: Source,
    sink: Sink,
    max_width: u32,
    max_height: u32,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    #[cfg(windows)]
    let _com = DesktopApartment::open()?;
    #[cfg(all(windows, hwenc))]
    let (source, sink) = {
        let mut source = source;
        let mut sink = sink;
        if sink.hardware && windows_capture::supports(&source) {
            match windows_capture::share(
                &mut source,
                &mut sink,
                (max_width, max_height),
                stop,
                report,
            ) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(error) if windows_capture::is_source_closed(&error) => {
                    bail!("Screen sharing stopped.");
                }
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "using CPU desktop capture");
                    sink.fallback_to_cpu();
                }
            }
        }
        (source, sink)
    };
    capture_screen_cpu(source, sink, max_width, max_height, stop, report)
}

fn capture_screen_cpu(
    source: Source,
    sink: Sink,
    max_width: u32,
    max_height: u32,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    let mut clock = effects::Cadence::default();
    let sink = Arc::new(Mutex::new(sink));
    let mut capture = Capture::start(source, &sink, max_width, max_height)?;
    // A screen, window or camera to share in its place, until it gives a
    // picture.
    let mut switching: Option<Capture> = None;
    let mut reported = None;
    while !stop.load(Ordering::Relaxed) {
        let rate = sink.lock().unwrap_or_else(|p| p.into_inner()).fps;
        if clock.ready(rate) {
            run_glib();
            capture.capture_frame();
            if let Some(next) = &mut switching {
                next.capture_frame();
            }
        }
        let seen = capture.seen();
        if let Some(failure) = &seen.failed {
            bail!(if reported.is_none() && portal_picks() {
                "Screen sharing was cancelled, or this desktop has no screen sharing dialog."
                    .to_owned()
            } else {
                failure.clone()
            });
        }
        if let Some((width, height)) = seen.size {
            let size = sink
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .filter
                .size(width, height);
            if reported != Some(size) {
                reported = Some(size);
                report(Report::Sharing {
                    width: size.0,
                    height: size.1,
                });
            }
        }
        drop(seen);
        if let Some(next) = &switching {
            let seen = next.seen();
            if let Some(failure) = &seen.failed {
                tracing::info!(failure, "sharing the same screen or window");
                drop(seen);
                switching = None;
            } else if seen.size.is_some() {
                drop(seen);
                capture = switching.take().expect("switching");
                // Discord shows what's shared now.
                let mut sink = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if sink.streaming && !sink.hide_preview {
                    sink.preview_due = Some(Instant::now());
                }
            }
        }
        let switch = {
            let seen = capture.seen();
            let mut sink = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let switch = sink.check(report)?;
            if let Some(picture) = seen.last_desktop_picture() {
                if sink.filter.dirty {
                    sink.frame(picture)?;
                } else if sink.writer.preview_refresh_requested() {
                    if let Some(filtered) = sink.filter.output.take() {
                        sink.write_preview(&filtered);
                        sink.filter.output = Some(filtered);
                    } else if !sink.filter.prefs.filters() {
                        sink.write_preview(picture);
                    }
                }
            }
            switch
        };
        if let Some(source) = switch {
            // A switch asked for while another waits replaces it.
            switching = None;
            match Capture::start(source, &sink, max_width, max_height) {
                Ok(next) => switching = Some(next),
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    "sharing the same screen or window"
                ),
            }
        }
    }
    Ok(())
}

/// A capturer sending a screen's, window's or camera's frames to the sink.
struct Capture {
    /// A screen's or window's, which gives a frame when asked.
    capturer: Option<livekit::webrtc::desktop_capturer::DesktopCapturer>,
    /// A camera's, which sends its frames from its own thread.
    _camera: Option<crate::camera::Camera>,
    captured: Arc<Mutex<Captured>>,
}

impl Capture {
    /// Starts capturing `source`, fitting its frames in `max_width` by
    /// `max_height`; where [`portal_picks`], a screen or window the system's
    /// dialog picks.
    fn start(
        source: Source,
        sink: &Arc<Mutex<Sink>>,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self> {
        if let Source::Camera(id) = &source {
            return Self::camera(id, sink, max_width, max_height);
        }
        use livekit::webrtc::desktop_capturer::{
            CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions,
        };
        let portal = portal_picks();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let kind = match source {
            // The system's screen sharing dialog picks a screen or window.
            _ if portal => DesktopCaptureSourceType::Generic,
            Source::Window(_) => DesktopCaptureSourceType::Window,
            _ => DesktopCaptureSourceType::Screen,
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let kind = match source {
            Source::Window(_) => DesktopCaptureSourceType::Window,
            _ => DesktopCaptureSourceType::Screen,
        };
        let mut options = DesktopCapturerOptions::new(kind);
        options.set_include_cursor(true);
        let mut capturer = DesktopCapturer::new(options)
            .context("Screen sharing isn't available on this system.")?;
        let captured = Arc::new(Mutex::new(Captured::default()));
        let (into, seen) = (sink.clone(), captured.clone());
        let source = if portal {
            None
        } else {
            let mut listed = capturer.get_source_list().into_iter();
            let found = match source {
                Source::Display(id) | Source::Window(id) => listed.find(|listed| listed.id() == id),
                _ => listed.next(),
            };
            Some(found.context("That screen or window is gone.")?)
        };
        capturer.start_capture(source, move |result| {
            let mut seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            match result {
                Ok(frame) => {
                    let (width, height) = desktop_size(&frame);
                    let Captured {
                        converted, scaled, ..
                    } = &mut *seen;
                    if converted.as_ref().is_none_or(|picture| {
                        (picture.width(), picture.height()) != (width, height)
                    }) {
                        *converted = Some(I420Buffer::new(width, height));
                    }
                    let picture = converted.as_mut().expect("created above");
                    let convert_started = (*CAPTURE_PROFILE).then(Instant::now);
                    convert_desktop(&frame, picture);
                    let scale_started = convert_started.map(|started| {
                        let done = Instant::now();
                        eprintln!(
                            "go-live profile stage=convert us={}",
                            (done - started).as_micros()
                        );
                        Instant::now()
                    });
                    let mut sink = into.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let normal = fit(width, height, max_width, max_height);
                    let size = sink.filter.size(normal.0, normal.1);
                    let shown = scale_i420_into(picture, scaled, size.0, size.1);
                    if let Some(started) = scale_started {
                        eprintln!(
                            "go-live profile stage=scale us={}",
                            started.elapsed().as_micros()
                        );
                    }
                    match sink.frame(shown) {
                        Ok(()) => seen.size = Some(size),
                        Err(error) => seen.failed = Some(format!("{error:#}")),
                    }
                }
                // While the dialog is open, or between frames.
                Err(CaptureError::Temporary) => {}
                Err(CaptureError::Permanent) => {
                    seen.failed
                        .get_or_insert_with(|| "Screen sharing stopped.".into());
                }
            }
        });
        Ok(Self {
            capturer: Some(capturer),
            _camera: None,
            captured,
        })
    }

    /// Films with the camera `id` into the sink, at the stream's size and
    /// frame rate at most. Each picture goes into a buffer kept for the next.
    fn camera(id: &str, sink: &Arc<Mutex<Sink>>, max_width: u32, max_height: u32) -> Result<Self> {
        let fps = sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .fps;
        let captured = Arc::new(Mutex::new(Captured::default()));
        let (into, seen) = (sink.clone(), captured.clone());
        let mut kept: Option<I420Buffer> = None;
        let mut scaled: Option<I420Buffer> = None;
        let camera = crate::camera::Camera::open_at(
            Some(id),
            (max_width, max_height, fps),
            Box::new(move |frame| {
                let size = (frame.width, frame.height);
                if kept
                    .as_ref()
                    .is_none_or(|picture| (picture.width(), picture.height()) != size)
                {
                    kept = Some(I420Buffer::new(frame.width, frame.height));
                }
                let picture = kept.as_mut().expect("made above");
                copy_planes(frame, picture);
                // The camera fits the stream already; an odd size, which
                // codecs can't take, loses a row or a column.
                let mut sink = into.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let normal = fit(size.0, size.1, max_width, max_height);
                let fitted = sink.filter.size(normal.0, normal.1);
                let shown = scale_i420_into(picture, &mut scaled, fitted.0, fitted.1);
                let taken = sink.frame(shown);
                drop(sink);
                let mut seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                match taken {
                    Ok(()) => seen.size = Some(fitted),
                    Err(error) => seen.failed = Some(format!("{error:#}")),
                }
            }),
        )?;
        Ok(Self {
            capturer: None,
            _camera: Some(camera),
            captured,
        })
    }

    /// Asks a screen's or window's capturer for a frame; a camera sends its
    /// own.
    fn capture_frame(&mut self) {
        if let Some(capturer) = &mut self.capturer {
            capturer.capture_frame();
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Captured> {
        self.captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Copies a camera's picture into `picture`, of the same size.
fn copy_planes(frame: &crate::picture::I420<'_>, picture: &mut I420Buffer) {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let (chroma_width, chroma_height) = (width.div_ceil(2), height.div_ceil(2));
    let (y_stride, u_stride, v_stride) = picture.strides();
    let into_strides = [y_stride, u_stride, v_stride];
    let (y, u, v) = picture.data_mut();
    for (plane, (from, into)) in [(frame.y, y), (frame.u, u), (frame.v, v)]
        .into_iter()
        .enumerate()
    {
        let (width, height) = if plane == 0 {
            (width, height)
        } else {
            (chroma_width, chroma_height)
        };
        let rows = from
            .chunks(frame.strides[plane] as usize)
            .zip(into.chunks_mut(into_strides[plane] as usize));
        for (from, into) in rows.take(height) {
            into[..width].copy_from_slice(&from[..width]);
        }
    }
}

/// A captured frame as an I420 picture of its size.
fn picture_of(frame: &livekit::webrtc::desktop_capturer::DesktopFrame) -> I420Buffer {
    let (width, height) = desktop_size(frame);
    let mut picture = I420Buffer::new(width, height);
    convert_desktop(frame, &mut picture);
    picture
}

fn desktop_size(frame: &livekit::webrtc::desktop_capturer::DesktopFrame) -> (u32, u32) {
    (frame.width().max(1) as u32, frame.height().max(1) as u32)
}

fn convert_desktop(
    frame: &livekit::webrtc::desktop_capturer::DesktopFrame,
    picture: &mut I420Buffer,
) {
    let (width, height) = (picture.width(), picture.height());
    let (y_stride, u_stride, v_stride) = picture.strides();
    let (y, u, v) = picture.data_mut();
    // libyuv's ARGB is B, G, R, A in memory, as the capturer's frames are.
    yuv_helper::argb_to_i420(
        frame.data(),
        frame.stride(),
        y,
        y_stride,
        u,
        u_stride,
        v,
        v_stride,
        width as i32,
        height as i32,
    );
}

/// How long [`glance`] waits for a picture of a screen that isn't black,
/// before showing the last it took, or none.
const GLANCE_WAIT: Duration = Duration::from_millis(1500);

/// Takes a picture of each of `screens`, as [`Job::Glance`] asks. A screen
/// that gives none goes without, and the rest still come.
fn glance(
    screens: &[u64],
    max_width: u32,
    max_height: u32,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) {
    let mut scratch = Vec::new();
    for &id in screens {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match glance_at(id, stop) {
            Ok(Some(picture)) => {
                let (width, height) = fit(picture.width(), picture.height(), max_width, max_height);
                let mut rgba = vec![0; (width * height * 4) as usize];
                as_i420(&picture).to_rgba(&mut scratch, &mut rgba, width, height);
                report(Report::Screen {
                    id,
                    width,
                    height,
                    rgba,
                });
            }
            Ok(None) => tracing::info!(id, "no picture of the screen came"),
            Err(error) => tracing::warn!(id, "no picture of the screen: {error:#}"),
        }
    }
}

/// A picture of the screen listed by `id`, at its own size.
fn glance_at(id: u64, stop: &AtomicBool) -> Result<Option<I420Buffer>> {
    #[cfg(windows)]
    let _com = DesktopApartment::open()?;
    use livekit::webrtc::desktop_capturer::{
        CaptureError, DesktopCaptureSourceType, DesktopCapturer, DesktopCapturerOptions,
    };
    let mut capturer = DesktopCapturer::new(DesktopCapturerOptions::new(
        DesktopCaptureSourceType::Screen,
    ))
    .context("Screen sharing isn't available on this system.")?;
    let source = capturer
        .get_source_list()
        .into_iter()
        .find(|listed| listed.id() == id)
        .context("That screen is gone.")?;
    // The last picture taken, and whether capture stopped for good.
    let taken = Arc::new(Mutex::new((None::<I420Buffer>, false)));
    let into = taken.clone();
    capturer.start_capture(Some(source), move |result| {
        let mut taken = into.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match result {
            Ok(frame) => taken.0 = Some(picture_of(&frame)),
            Err(CaptureError::Temporary) => {}
            Err(CaptureError::Permanent) => taken.1 = true,
        }
    });
    // A screen's first picture can come black, before the system has
    // drawn it for the capturer.
    let deadline = Instant::now() + GLANCE_WAIT;
    loop {
        capturer.capture_frame();
        let mut taken = taken
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lit = taken.0.as_ref().is_some_and(|picture| !is_black(picture));
        if lit || taken.1 || Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
            return Ok(taken.0.take());
        }
        drop(taken);
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Pixels in a report as base64: a third bigger than they are, where JSON's
/// array of numbers would be up to four times.
mod base64_pixels {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(pixels: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(pixels))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        // base64 has nothing JSON escapes, so the line lends it as it is.
        let text = <&str>::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

/// Whether streams encode on the GPU where it has an encoder: Settings'
/// choice, on until the UI says.
static HARDWARE: AtomicBool = AtomicBool::new(true);

/// Whether streams started from now on publish local previews at full stream resolution.
static ENHANCED_PREVIEW: AtomicBool = AtomicBool::new(true);

/// Whether outgoing Go Live stream preview thumbnails are suppressed for privacy.
static HIDE_STREAM_PREVIEW: AtomicBool = AtomicBool::new(false);

/// Whether 30s Stream Clips (Instant Replay) packet buffering is enabled.
static INSTANT_REPLAY: AtomicBool = AtomicBool::new(false);

/// Encodes streams started from now on with the GPU's encoder, or not.
pub fn set_hardware_encoding(on: bool) {
    HARDWARE.store(on, Ordering::Relaxed);
}

/// Shows local Go Live previews at full stream resolution and FPS from the next stream.
pub fn set_enhanced_live_preview(on: bool) {
    ENHANCED_PREVIEW.store(on, Ordering::Relaxed);
}

/// Whether enhanced local Go Live preview quality is enabled for the next stream.
pub fn enhanced_live_preview() -> bool {
    ENHANCED_PREVIEW.load(Ordering::Relaxed)
}

/// Suppresses or resumes generating/uploading outgoing Go Live stream previews.
pub fn set_hide_stream_preview(hide: bool) {
    HIDE_STREAM_PREVIEW.store(hide, Ordering::Relaxed);
}

/// Whether outgoing Go Live stream preview thumbnails are hidden.
pub fn hide_stream_preview() -> bool {
    HIDE_STREAM_PREVIEW.load(Ordering::Relaxed)
}

/// Enables or disables 30s Stream Clips replay buffering for streams started from now on.
pub fn set_instant_replay(enabled: bool) {
    INSTANT_REPLAY.store(enabled, Ordering::Relaxed);
}

/// Whether 30s Stream Clips replay buffering is enabled.
pub fn instant_replay() -> bool {
    INSTANT_REPLAY.load(Ordering::Relaxed)
}

/// Active live stream worker PIDs tracked for lightweight Resource Monitor inspection.
static ACTIVE_WORKERS: std::sync::LazyLock<Mutex<Vec<(u32, &'static str)>>> =
    std::sync::LazyLock::new(|| Mutex::new(Vec::new()));

static WORKER_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Invalidates process samples across registration changes, including PID reuse.
pub fn worker_revision() -> u64 {
    WORKER_REVISION.load(std::sync::atomic::Ordering::Acquire)
}

/// Returns `(pid, kind)` for every currently active Go Live / media worker process.
pub fn active_worker_pids() -> Vec<(u32, &'static str)> {
    ACTIVE_WORKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn register_worker_pid(pid: u32, kind: &'static str) {
    let mut active = ACTIVE_WORKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !active.iter().any(|&(p, _)| p == pid) {
        active.push((pid, kind));
        WORKER_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

fn unregister_worker_pid(pid: u32) {
    let mut active = ACTIVE_WORKERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    active.retain(|&(p, _)| p != pid);
    WORKER_REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Yapfast's handle on a running worker. Dropping it schedules non-blocking
/// graceful termination on a bounded background reaper thread.
pub struct Worker {
    /// Shared with the thread reading its reports, which waits on it when
    /// it ends without saying so.
    child: Arc<Mutex<Child>>,
    pid: u32,
    stdin: Option<channel::SyncSender<String>>,
    slot: Arc<WorkerSlot>,
    /// Ensures Windows kills the worker immediately if the parent process
    /// exits or panics without running [`Drop`].
    #[cfg(windows)]
    job: Option<ProcessJob>,
}

#[cfg(windows)]
struct ProcessJob(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
// SAFETY: A Win32 Job Object handle is process-wide and not thread-affine;
// closing it tears down assigned processes via JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
unsafe impl Send for ProcessJob {}

#[cfg(windows)]
// SAFETY: The handle is never accessed after initialization except in Drop.
unsafe impl Sync for ProcessJob {}

#[cfg(windows)]
impl Drop for ProcessJob {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an owned Job Object handle from `CreateJobObjectW`.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
impl ProcessJob {
    fn attach(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: Valid pointers and buffer sizes for an anonymous Win32 Job Object
        // configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
        unsafe {
            let Ok(job) = CreateJobObjectW(None, None) else {
                tracing::debug!("could not create stream worker job object");
                return None;
            };
            let holder = Self(job);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Err(error) = SetInformationJobObject(
                holder.0,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) {
                tracing::debug!(%error, "could not configure stream worker job object");
                return None;
            }
            if let Err(error) = AssignProcessToJobObject(holder.0, HANDLE(child.as_raw_handle())) {
                tracing::debug!(%error, "could not assign stream worker to job object");
                return None;
            }
            Some(holder)
        }
    }
}

impl Worker {
    /// Operating-system process id of this running worker.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Starts sharing `source`, with frames for the UI in a new [`Frames`].
    pub fn share(
        source: Source,
        quality: StreamQuality,
        include_audio_pid: Option<u32>,
    ) -> Result<(Self, Frames, mpsc::UnboundedReceiver<Report>)> {
        let source = picked(source);
        let enhanced_preview = ENHANCED_PREVIEW.load(Ordering::Relaxed);
        let (width, height) = bounds(quality.resolution);
        let frames = if enhanced_preview {
            Frames::create_i420(width, height)?
        } else {
            Frames::create_i420(PREVIEW_WIDTH, PREVIEW_HEIGHT)?
        };
        frames.set_preview_visible(false);
        let job = Job::Share {
            source,
            effects: crate::media_fx::current().video,
            frames: frames.path().context("the video frames file has no name")?,
            width,
            height,
            fps: quality.fps,
            effort: if quality.high_quality {
                Effort::High
            } else {
                Effort::Light
            },
            hardware: HARDWARE.load(Ordering::Relaxed),
            include_audio_pid,
            enhanced_preview,
            hide_preview: HIDE_STREAM_PREVIEW.load(Ordering::Relaxed),
            replay_enabled: INSTANT_REPLAY.load(Ordering::Relaxed),
            network: yapfast_discord::net::worker_config(),
        };
        let (mut worker, reports) = Self::start(&job)?;
        if !crate::media_fx::current().call.game {
            worker.replay_sound(false)?;
        }
        Ok((worker, frames, reports))
    }

    /// Starts taking pictures of `screens` for the share menu, each fitting
    /// `width` by `height`. They come as [`Report::Screen`]s, then
    /// [`Report::Ended`].
    pub fn glance(
        screens: Vec<u64>,
        width: u32,
        height: u32,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Report>)> {
        Self::start(&Job::Glance {
            screens,
            width,
            height,
        })
    }

    /// Starts watching the stream at `server`, with pictures for the UI in a
    /// new [`Frames`].
    pub fn watch(
        server: &StreamServer,
        speakers: Option<String>,
        deafened: bool,
        volume: f32,
        paused: bool,
    ) -> Result<(Self, Frames, mpsc::UnboundedReceiver<Report>)> {
        let frames = Frames::create_i420(WATCH_WIDTH, WATCH_HEIGHT)?;
        let job = Job::Watch {
            server: server.clone(),
            frames: frames.path().context("the video frames file has no name")?,
            width: WATCH_WIDTH,
            height: WATCH_HEIGHT,
            speakers,
            deafened,
            volume,
            paused,
            replay_enabled: INSTANT_REPLAY.load(Ordering::Relaxed),
            network: yapfast_discord::net::worker_config(),
        };
        let (mut worker, reports) = Self::start(&job)?;
        if !crate::media_fx::current().call.game {
            worker.replay_sound(false)?;
        }
        Ok((worker, frames, reports))
    }

    /// Starts playing the video file at `file`, which may still be
    /// downloading, with pictures that fit `width` by `height` for the UI in
    /// a new [`Frames`].
    pub fn play(
        file: PathBuf,
        size: Option<u64>,
        (width, height): (u32, u32),
        speakers: Option<String>,
        volume: f32,
    ) -> Result<(Self, Frames, mpsc::UnboundedReceiver<Report>)> {
        let frames = if (width, height) == (0, 0) {
            Frames::create(2, 2)?
        } else {
            Frames::create(PLAY_WIDTH, PLAY_HEIGHT)?
        };
        let job = Job::Play {
            file,
            size,
            frames: frames.path().context("the video frames file has no name")?,
            width: width.min(PLAY_WIDTH),
            height: height.min(PLAY_HEIGHT),
            speakers,
            volume,
        };
        let (worker, reports) = Self::start(&job)?;
        Ok((worker, frames, reports))
    }

    /// Tells a playing video worker what to do.
    pub fn tell(&mut self, control: &Control) -> Result<()> {
        self.control(control)
    }

    /// Tells a watching worker whether to play the stream's sound.
    pub fn hear(&mut self, hearing: bool) -> Result<()> {
        self.control(&Control::Hear(hearing))
    }

    /// Tells a watching worker how loud to play the stream's sound.
    pub fn volume(&mut self, volume: f32) -> Result<()> {
        self.control(&Control::Volume(volume))
    }

    /// Tells a watching worker whether Discord reports the stream as paused.
    pub fn stream_paused(&mut self, paused: bool) -> Result<()> {
        self.control(&Control::StreamPaused(paused))
    }

    /// Tells a watching worker to save the last ~30 seconds of the stream.
    /// Feed an isolated replay worker synthetic call blocks through the same
    /// snapshot transfer used by the Discord voice loop.
    #[cfg(feature = "test-fixtures")]
    pub fn save_fixture_conversation(
        &mut self,
        command: crate::voice::Command,
        blocks: impl IntoIterator<Item = (Instant, bool, [f32; 960])>,
    ) -> Result<()> {
        let crate::voice::Command::SaveClip { path, at, .. } = command else {
            bail!("expected a clip command")
        };
        let mut history = crate::conversation::History::default();
        history.configure(
            true,
            crate::media_fx::CallFx {
                mic: true,
                people: true,
                ..Default::default()
            },
        );
        history.game_since(at - Duration::from_secs(35));
        for (time, mic, samples) in blocks {
            history.push(time, mic, &samples);
        }
        self.save_conversation(path, history.snapshot(at))
    }

    pub(crate) fn save_conversation(
        &mut self,
        path: PathBuf,
        audio: crate::conversation::Snapshot,
    ) -> Result<()> {
        self.control(&Control::Conversation {
            path,
            audio: audio.publish()?,
        })
    }

    pub fn save_clip(&mut self, path: PathBuf) -> Result<()> {
        self.control(&Control::SaveClip { path })
    }

    /// Hands the worker the server Discord started the stream on, carrying the
    /// latest effective network settings ahead of socket creation.
    pub fn send(&mut self, server: &StreamServer) -> Result<()> {
        self.control(&Control::Network(yapfast_discord::net::worker_config()))?;
        self.control(&Control::Send(server.clone()))
    }

    /// Tells a sharing worker to share `source` in place of what it shares.
    pub fn switch(&mut self, source: Source) -> Result<()> {
        self.control(&Control::Switch(picked(source)))
    }

    /// Updates the sibling playback worker PID captured into shared sound.
    pub fn include_audio_pid(&mut self, pid: Option<u32>) -> Result<()> {
        self.control(&Control::IncludeAudioPid(pid))
    }

    /// Suppresses or resumes generating preview thumbnails while sharing.
    pub fn hide_preview(&mut self, hide: bool) -> Result<()> {
        self.control(&Control::HidePreview(hide))
    }

    pub(crate) fn replay_sound(&mut self, on: bool) -> Result<()> {
        self.control(&Control::ReplaySound(on))
    }

    pub fn set_effects(&mut self, prefs: VideoFx) -> Result<()> {
        self.control(&Control::Effects(prefs))
    }

    pub fn set_replay_enabled(&mut self, enabled: bool) -> Result<()> {
        self.control(&Control::ReplayEnabled(enabled))
    }

    fn control(&mut self, control: &Control) -> Result<()> {
        let line = serde_json::to_string(control)?;
        self.stdin
            .as_ref()
            .context("the stream worker has stopped")?
            .try_send(line)
            .map_err(|error| match error {
                channel::TrySendError::Full(_) => {
                    anyhow!("the stream worker is not reading controls")
                }
                channel::TrySendError::Disconnected(_) => anyhow!("the stream worker has stopped"),
            })
    }

    fn start(job: &Job) -> Result<(Self, mpsc::UnboundedReceiver<Report>)> {
        // Tests run from their own binary, so they name Yapfast's.
        let program = match std::env::var_os("YAPFAST_STREAM_WORKER") {
            Some(program) => PathBuf::from(program),
            None => running_yapfast()?,
        };
        let slot = WorkerSlot::acquire()?;
        let line = serde_json::to_string(job)?;
        let mut child = Command::new(program)
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(crate::logging::for_worker())
            .spawn()
            .context("could not start the stream worker")?;
        #[cfg(windows)]
        let process_job = ProcessJob::attach(&child);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let pid = child.id();
        let child = Arc::new(Mutex::new(child));
        let mut worker = Self {
            child: child.clone(),
            pid,
            stdin: None,
            slot: slot.clone(),
            #[cfg(windows)]
            job: process_job,
        };
        register_worker_pid(pid, job.kind());
        #[cfg(windows)]
        if worker.job.is_none() {
            bail!("could not supervise the stream worker");
        }
        worker.stdin = Some(control_writer(
            stdin.context("missing stream input")?,
            line,
            slot.clone(),
        )?);
        let (reports, receiver) = mpsc::unbounded_channel();
        let unexpected = match job {
            Job::Play { .. } => "The video stopped unexpectedly.",
            _ => "Screen sharing stopped unexpectedly.",
        };
        let mut last = Last::new(job);
        let waited = child.clone();
        // The caller's, so a test's logger hears this thread too.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        if let Err(error) = std::thread::Builder::new()
            .name("yapfast-stream-reports".into())
            .spawn(move || {
                let _logging = tracing::dispatcher::set_default(&dispatch);
                let _slot = slot;
                let mut ended = false;
                for line in stdout
                    .into_iter()
                    .flat_map(|stdout| BufReader::new(stdout).lines().map_while(Result::ok))
                {
                    match serde_json::from_str::<Report>(&line) {
                        Ok(Report::NetworkStatus(update)) => {
                            yapfast_discord::connectivity::merge_worker_update(update);
                        }
                        Ok(report) => {
                            ended |= matches!(report, Report::Ended { .. });
                            last.saw(&report);
                            if reports.send(report).is_err() {
                                return;
                            }
                        }
                        Err(error) => tracing::warn!(%error, "unknown stream worker report"),
                    }
                }
                if !ended {
                    last.log(exited(&waited));
                    let _ = reports.send(Report::Ended {
                        error: Some(unexpected.into()),
                    });
                }
            })
        {
            return Err(error).context("could not start the stream worker");
        }
        Ok((worker, receiver))
    }
}

/// The Yapfast that's running, to start as the worker. On Linux that's
/// `/proc/self/exe`, which still opens after a rebuild or an update replaced
/// Yapfast's file, where its path names a deleted file; it also keeps the worker
/// the same version as the window it talks to.
fn running_yapfast() -> Result<PathBuf> {
    if cfg!(target_os = "linux") {
        return Ok(PathBuf::from("/proc/self/exe"));
    }
    std::env::current_exe().context("could not find Yapfast to start streaming")
}

/// What a worker's reports last said about its job, to log if it ends
/// without saying why.
struct Last {
    job: &'static str,
    /// The encoder's engine and codec, once a share reports how it goes out.
    encoder: Option<(String, String)>,
    /// The size reported, or the size the job fits in until one is.
    size: (u32, u32),
    reported: bool,
}

impl Last {
    fn new(job: &Job) -> Self {
        Self {
            job: job.kind(),
            encoder: None,
            size: job.bounds(),
            reported: false,
        }
    }

    fn saw(&mut self, report: &Report) {
        match report {
            Report::Sharing { width, height } | Report::Opened { width, height, .. } => {
                (self.size, self.reported) = ((*width, *height), true);
            }
            Report::Sending(stats) => {
                (self.size, self.reported) = ((stats.width, stats.height), true);
                self.encoder = Some((stats.engine.clone(), stats.codec.clone()));
            }
            _ => {}
        }
    }

    /// Warns that the worker ended without a [`Report::Ended`], and how.
    /// What it wrote to standard error before that is already in the log,
    /// through [`crate::logging::for_worker`].
    fn log(&self, exit: String) {
        let (width, height) = self.size;
        let (engine, codec) = self
            .encoder
            .as_ref()
            .map_or(("unknown", "unknown"), |(engine, codec)| {
                (engine.as_str(), codec.as_str())
            });
        let size = if self.reported {
            format!("{width}x{height}")
        } else {
            format!("up to {width}x{height}")
        };
        tracing::warn!(
            job = self.job,
            engine,
            codec,
            size,
            exit,
            "the stream worker ended without saying why"
        );
    }
}

/// How the worker ended, once its output closed: it has exited by then, or
/// is about to.
fn exited(child: &Mutex<Child>) -> String {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let waited = child.lock().map(|mut child| child.try_wait());
        match waited {
            Ok(Ok(Some(status))) => return how(status),
            Ok(Ok(None)) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(Ok(None)) => return "still running".into(),
            Ok(Err(error)) => return format!("unknown ({error})"),
            Err(_) => return "unknown".into(),
        }
    }
}

/// An exit status for the log: the signal that killed it on Unix, such as
/// `signal=11 (SIGSEGV)`, or its exit code.
fn how(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let core = if status.core_dumped() {
                ", core dumped"
            } else {
                ""
            };
            return match signal_name(signal) {
                Some(name) => format!("signal={signal} ({name}{core})"),
                None => format!("signal={signal}{core}"),
            };
        }
    }
    match status.code() {
        // Windows reports a crash as an NTSTATUS code, such as 0xC0000005
        // for an access violation.
        #[cfg(windows)]
        Some(code) if code < 0 => format!("code={code} ({:#010X})", code as u32),
        Some(code) => format!("code={code}"),
        None => status.to_string(),
    }
}

/// The name of a signal that commonly ends a process.
#[cfg(unix)]
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        #[cfg(target_os = "linux")]
        7 => "SIGBUS",
        #[cfg(not(target_os = "linux"))]
        10 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        15 => "SIGTERM",
        _ => return None,
    })
}

/// Bounded background shutdown reaper so dropping a [`Worker`] never blocks
/// UI or async voice threads on stdin writes or 500 ms child exit waits.
const WORKER_GRACE_STOP: Duration = Duration::from_millis(500);
const MAX_WORKERS: usize = 32;
static ADMITTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Reserve before spawn. A slot stays charged until the process AND both pipe
/// threads are gone, including on startup failure and during asynchronous reap.
struct WorkerSlot;
impl WorkerSlot {
    fn acquire() -> Result<Arc<Self>> {
        if !worker_reaper().running.load(Ordering::Acquire) {
            bail!("worker reaper unavailable");
        }
        ADMITTED
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_WORKERS).then_some(n + 1)
            })
            .map_err(|_| anyhow!("too many active or stopping media workers"))?;
        Ok(Arc::new(Self))
    }
}
impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ADMITTED.fetch_sub(1, Ordering::AcqRel);
        worker_reaper().drained.notify_all();
    }
}

fn control_writer(
    mut stdin: ChildStdin,
    line: String,
    slot: Arc<WorkerSlot>,
) -> Result<channel::SyncSender<String>> {
    let (tx, rx) = channel::sync_channel::<String>(16);
    std::thread::Builder::new()
        .name("yapfast-worker-controls".into())
        .spawn(move || {
            let _slot = slot;
            for command in std::iter::once(line).chain(rx) {
                if writeln!(stdin, "{command}").is_err() {
                    break;
                }
            }
            // EOF has exactly the same stop semantics as a stop line in serve().
        })?;
    Ok(tx)
}

struct ReapJob {
    child: Arc<Mutex<Child>>,
    pid: u32,
    #[cfg(windows)]
    job: Option<ProcessJob>,
    deadline: Instant,
    _slot: Arc<WorkerSlot>,
}

struct ReaperState {
    pending: VecDeque<ReapJob>,
}

struct WorkerReaper {
    running: AtomicBool,
    state: Mutex<ReaperState>,
    wake: std::sync::Condvar,
    drained: std::sync::Condvar,
}

static WORKER_REAPER: std::sync::OnceLock<Arc<WorkerReaper>> = std::sync::OnceLock::new();

fn worker_reaper() -> &'static Arc<WorkerReaper> {
    WORKER_REAPER.get_or_init(|| {
        let reaper = Arc::new(WorkerReaper {
            running: AtomicBool::new(true),
            state: Mutex::new(ReaperState {
                pending: VecDeque::new(),
            }),
            wake: std::sync::Condvar::new(),
            drained: std::sync::Condvar::new(),
        });
        let bg = reaper.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("yapfast-worker-reaper".into())
            .spawn(move || reaper_loop(bg))
        {
            reaper.running.store(false, Ordering::Release);
            tracing::warn!(%error, "could not spawn worker shutdown reaper thread");
        }
        reaper
    })
}

fn reaper_loop(reaper: Arc<WorkerReaper>) {
    let mut active: Vec<ReapJob> = Vec::new();
    loop {
        {
            let mut state = reaper
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while state.pending.is_empty() && active.is_empty() {
                reaper.drained.notify_all();
                state = reaper
                    .wake
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            while let Some(job) = state.pending.pop_front() {
                active.push(job);
            }
        }
        let now = Instant::now();
        let mut idx = 0;
        while idx < active.len() {
            let exited = {
                let mut child = active[idx]
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                matches!(child.try_wait(), Ok(Some(_)))
            };
            if exited {
                let done = active.swap_remove(idx);
                #[cfg(windows)]
                drop(done.job);
                unregister_worker_pid(done.pid);
                continue;
            }
            if now >= active[idx].deadline {
                let item = &mut active[idx];
                #[cfg(windows)]
                drop(item.job.take());
                let mut child = item
                    .child
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Err(error) = child.kill() {
                    tracing::warn!(pid=item.pid,%error,"worker termination failed");
                }
                item.deadline = now + Duration::from_secs(1);
            }
            idx += 1;
        }
        if !active.is_empty() {
            let state = reaper
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending.is_empty() {
                let _ = reaper
                    .wake
                    .wait_timeout(state, Duration::from_millis(10))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
}

/// Waits up to `timeout` for any in-flight background worker shutdowns to finish
/// cleanly (used during application exit so zero orphan worker processes survive).
pub fn flush_worker_shutdowns(timeout: Duration) {
    let Some(reaper) = WORKER_REAPER.get() else {
        return;
    };
    let deadline = Instant::now() + timeout;
    loop {
        if ADMITTED.load(Ordering::Acquire) == 0 {
            let state = reaper
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending.is_empty() {
                return;
            }
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            // Never steal work back from the reaper onto the exiting UI thread.
            tracing::warn!(
                remaining = ADMITTED.load(Ordering::Acquire),
                "worker cleanup still in progress"
            );
            return;
        };
        let state = reaper
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = reaper
            .drained
            .wait_timeout(state, remaining.min(Duration::from_millis(25)))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let job = ReapJob {
            child: self.child.clone(),
            pid: self.pid,
            _slot: self.slot.clone(),
            #[cfg(windows)]
            job: self.job.take(),
            deadline: Instant::now() + WORKER_GRACE_STOP,
        };
        let reaper = worker_reaper();
        drop(self.stdin.take());
        let mut state = reaper
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending.push_back(job);
        reaper.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker that dies without a [`Report::Ended`] logs a warning with
    /// how it ended and the job it had, and the UI still gets the popup's
    /// error.
    #[cfg(unix)]
    #[test]
    fn a_worker_that_dies_says_how() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let died = |script: &str| {
            let worker = directory.path().join("worker");
            std::fs::write(&worker, format!("#!/bin/sh\nread job\n{script}\n")).unwrap();
            std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();
            let logged = Arc::new(Mutex::new(Vec::new()));
            let writer = logged.clone();
            let logger = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || Logged(writer.clone()))
                .finish();
            let _logging = tracing::subscriber::set_default(logger);
            // Only this test starts a worker.
            unsafe { std::env::set_var("YAPFAST_STREAM_WORKER", &worker) };
            let (worker, mut reports) = Worker::start(&Job::Glance {
                screens: vec![],
                width: 320,
                height: 180,
            })
            .unwrap();
            assert_eq!(
                reports.blocking_recv(),
                Some(Report::Ended {
                    error: Some("Screen sharing stopped unexpectedly.".into())
                })
            );
            drop(worker);
            String::from_utf8(logged.lock().unwrap().clone()).unwrap()
        };

        // No core file: the shell's would be in the way.
        let log = died("ulimit -c 0; kill -SEGV $$");
        assert!(log.contains("WARN"), "{log}");
        assert!(
            log.contains("the stream worker ended without saying why"),
            "{log}"
        );
        assert!(log.contains("exit=\"signal=11 (SIGSEGV"), "{log}");
        assert!(log.contains("job=\"glance\""), "{log}");
        assert!(log.contains("size=\"up to 320x180\""), "{log}");
        assert!(log.contains("engine=\"unknown\""), "{log}");

        let log = died("exit 3");
        assert!(log.contains("exit=\"code=3\""), "{log}");
    }

    /// Collects a test's log.
    #[cfg(unix)]
    struct Logged(Arc<Mutex<Vec<u8>>>);

    #[cfg(unix)]
    impl Write for Logged {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn says_which_signal_ended_it() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(how(ExitStatus::from_raw(11)), "signal=11 (SIGSEGV)");
        assert_eq!(
            how(ExitStatus::from_raw(6 | 0x80)),
            "signal=6 (SIGABRT, core dumped)"
        );
        assert_eq!(how(ExitStatus::from_raw(1 << 8)), "code=1");
    }

    #[test]
    fn the_worker_is_the_running_yapfast() {
        // Here that's the test binary, which lists its tests and exits.
        let program = running_yapfast().unwrap();
        let status = std::process::Command::new(program)
            .args(["--list", "--format", "terse"])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn late_desktop_capture_skips_expired_deadlines() {
        let elapsed = Duration::from_millis;
        assert_eq!(next_capture_index(0, elapsed(0), 60), 1);
        assert_eq!(next_capture_index(1, elapsed(17), 60), 2);
        assert_eq!(next_capture_index(2, elapsed(100), 60), 7);
        assert_eq!(next_capture_index(7, elapsed(117), 60), 8);
    }

    #[test]
    fn fits_frames_with_even_sizes() {
        assert_eq!(fit(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit(3440, 1440, 1280, 720), (1280, 534));
        assert_eq!(fit(801, 601, 1280, 720), (800, 600), "never larger");
    }

    /// With the GPU, AV1 and H265 before H264 where they open, and an
    /// encoder for the first; without it, H264 alone, on x264.
    #[test]
    fn offers_the_gpus_codecs_first() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (_controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: true,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: false,
            hide_preview: false,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let probe = I420Buffer::new(320, 180);
        let (offers, encoder) = sink.offers(Input::I420(&probe)).unwrap();
        eprintln!("offering {offers:?}, encoding with {}", encoder.engine());
        assert_eq!(offers.last(), Some(&Codec::H264));
        let mut order = [Codec::Av1, Codec::H265, Codec::H264].iter();
        assert!(
            offers.iter().all(|codec| order.any(|next| next == codec)),
            "in order"
        );
        assert_eq!(encoder.codec(), offers[0]);
        sink.hardware = false;
        let (offers, encoder) = sink.offers(Input::I420(&probe)).unwrap();
        assert_eq!((offers, encoder.engine()), (vec![Codec::H264], "x264"));
    }

    #[test]
    fn a_lost_outgoing_link_requests_a_new_server_after_the_move_grace() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (_controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: true,
            preview_due: Some(Instant::now()),
            hide_preview: false,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let mut reports = Vec::new();
        sink.lost_link("I/O closed".into(), &mut |report| reports.push(report));
        assert!(reports.is_empty());
        assert!(sink.streaming);

        sink.lost = Some(Instant::now() - MOVE_GRACE);
        sink.lost_link("I/O closed".into(), &mut |report| reports.push(report));
        assert_eq!(
            reports,
            [Report::ReconnectShare {
                reason: "I/O closed".into(),
            }]
        );
        assert!(!sink.streaming);
        assert!(sink.preview_due.is_none() && sink.lost.is_none());
        assert!(sink.check(&mut |report| reports.push(report)).is_ok());
        assert_eq!(reports.len(), 1);
    }

    #[test]
    fn previews_what_it_sends_at_a_smaller_size() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (_controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: false,
            hide_preview: false,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        frames.set_preview_visible(false);
        // A 1080p picture, mid-grey: luma and chroma halfway.
        let mut picture = I420Buffer::new(SHARE_WIDTH, SHARE_HEIGHT);
        let (y, u, v) = picture.data_mut();
        y.fill(126);
        u.fill(128);
        v.fill(128);
        sink.frame(&mut picture).unwrap();
        assert!(frames.take(|_, _, _| ()).is_none());

        // Reopening a preview republishes the last picture even if the
        // capturer has nothing new to offer.
        let capture = Captured {
            size: Some((SHARE_WIDTH, SHARE_HEIGHT)),
            converted: Some(picture),
            ..Captured::default()
        };
        frames.set_preview_visible(true);
        assert!(sink.writer.preview_refresh_requested());
        sink.write_preview(capture.last_desktop_picture().unwrap());
        assert!(!sink.writer.preview_refresh_requested());
        let (width, height, first) = frames
            .take(|width, height, pixels| (width, height, pixels[..4].to_vec()))
            .unwrap();
        assert_eq!((width, height), (PREVIEW_WIDTH, PREVIEW_HEIGHT));
        assert!(
            first[..3].iter().all(|&level| level.abs_diff(128) < 4),
            "{first:?}"
        );
        assert_eq!(first[3], 255);

        let full_frames = Frames::create(SHARE_WIDTH, SHARE_HEIGHT).unwrap();
        let (_full_controls, full_received) = channel::channel();
        let mut full_sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&full_frames.path().unwrap()).unwrap(),
            controls: full_received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (SHARE_WIDTH, SHARE_HEIGHT),
            started: Instant::now(),
            streaming: false,
            hide_preview: false,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let mut full_picture = I420Buffer::new(SHARE_WIDTH, SHARE_HEIGHT);
        full_picture.data_mut().0.fill(126);
        full_picture.data_mut().1.fill(128);
        full_picture.data_mut().2.fill(128);
        full_sink.frame(&mut full_picture).unwrap();
        assert_eq!(
            full_frames.take(|w, h, _| (w, h)),
            Some((SHARE_WIDTH, SHARE_HEIGHT))
        );
    }

    #[test]
    fn switches_to_the_last_source_asked_for() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::new(30, VideoFx::default()),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: false,
            hide_preview: false,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let mut report = |_| {};
        assert_eq!(sink.check(&mut report).unwrap(), None);
        controls.send(Control::Switch(Source::Display(1))).unwrap();
        let prefs = VideoFx {
            enabled: true,
            fps: 13,
            damage: 1,
            height: 144,
            ..Default::default()
        };
        controls.send(Control::Effects(prefs)).unwrap();
        controls.send(Control::Switch(Source::Window(2))).unwrap();
        assert_eq!(sink.check(&mut report).unwrap(), Some(Source::Window(2)));
        assert_eq!(sink.fps, 13);
        assert_eq!(sink.filter.size(1280, 720), (256, 144));
        assert_eq!(sink.filter.prefs, prefs);
        controls.send(Control::Effects(VideoFx::default())).unwrap();
        assert_eq!(sink.check(&mut report).unwrap(), None);
        assert_eq!(sink.fps, 30);
        assert_eq!(sink.filter.size(1280, 720), (1280, 720));
    }

    #[test]
    fn control_include_audio_pid_round_trips_and_updates_sink() {
        let serialized_some = serde_json::to_string(&Control::IncludeAudioPid(Some(4242))).unwrap();
        let parsed_some: Control = serde_json::from_str(&serialized_some).unwrap();
        let serialized_none = serde_json::to_string(&Control::IncludeAudioPid(None)).unwrap();
        let parsed_none: Control = serde_json::from_str(&serialized_none).unwrap();

        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: false,
            hide_preview: false,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let mut report = |_| {};
        controls.send(parsed_some).unwrap();
        sink.check(&mut report).unwrap();
        assert_eq!(sink.include_audio_pid, Some(4242));
        controls.send(parsed_none).unwrap();
        sink.check(&mut report).unwrap();
        assert_eq!(sink.include_audio_pid, None);
    }

    #[test]
    fn previews_a_stream_once_its_picture_shows() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        frames.set_preview_visible(false);
        let (_controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: false,
            preview_due: Some(Instant::now()),
            hide_preview: false,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let mut picture = I420Buffer::new(SHARE_WIDTH, SHARE_HEIGHT);
        let (y, u, v) = picture.data_mut();
        y.fill(16);
        u.fill(128);
        v.fill(128);
        sink.frame(&mut picture).unwrap();
        assert_eq!(sink.thumbnail, None, "not while the screen is black");
        assert!(frames.take(|_, _, _| ()).is_none());
        picture.data_mut().0.fill(126);
        sink.frame(&mut picture).unwrap();
        assert!(frames.take(|_, _, _| ()).is_none());
        let thumbnail = sink
            .thumbnail_rx
            .take()
            .expect("background thumbnail job")
            .recv_timeout(Duration::from_secs(5))
            .expect("thumbnail result")
            .expect("valid thumbnail");
        let jpeg = thumbnail
            .strip_prefix("data:image/jpeg;base64,")
            .map(|data| {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap()
            })
            .unwrap();
        let shown = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((shown.width(), shown.height()), (512, 288));
        sink.frame(&mut picture).unwrap();
        assert_eq!(sink.thumbnail, None, "the next one comes seconds later");

        // Privacy toggle stops outgoing preview capture immediately and clears pending thumbnails.
        let (controls, received) = channel::channel();
        sink.controls = received;
        sink.preview_due = Some(Instant::now());
        sink.thumbnail = Some("data:image/jpeg;base64,abc".into());
        let mut reports = Vec::new();
        controls.send(Control::HidePreview(true)).unwrap();
        sink.check(&mut |report| reports.push(report)).unwrap();
        assert!(sink.hide_preview);
        assert!(sink.preview_due.is_none());
        assert!(sink.thumbnail.is_none());
        assert!(reports.is_empty());
        sink.frame(&mut picture).unwrap();
        assert!(sink.thumbnail.is_none(), "no preview while hidden");

        // Re-enabling preview resumes scheduling when streaming.
        sink.streaming = true;
        controls.send(Control::HidePreview(false)).unwrap();
        sink.check(&mut |report| reports.push(report)).unwrap();
        assert!(!sink.hide_preview);
        assert!(sink.preview_due.is_some());
    }

    #[test]
    fn serves_a_test_pattern_until_stopped() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let job = Job::Share {
            effects: VideoFx::default(),
            source: Source::TestPattern,
            frames: frames.path().unwrap(),
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            fps: 60,
            effort: Effort::Light,
            hardware: false,
            include_audio_pid: None,
            enhanced_preview: false,
            hide_preview: false,
            replay_enabled: false,
            network: Default::default(),
        };
        let (input, mut feed) = std::io::pipe().unwrap();
        writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
        let (sender, reports) = std::sync::mpsc::channel();
        let serving = std::thread::spawn(move || {
            serve(Box::new(BufReader::new(input)), &mut |report| {
                sender.send(report).unwrap();
            });
        });
        assert_eq!(reports.recv().unwrap(), Report::Ready);
        assert_eq!(
            reports.recv().unwrap(),
            Report::Sharing {
                width: 640,
                height: 360
            }
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let size = loop {
            if let Some(size) = frames.take(|width, height, pixels| (width, height, pixels.len())) {
                break size;
            }
            assert!(Instant::now() < deadline, "no frame arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(size, (640, 360, 640 * 360 * 4));
        writeln!(feed, "stop").unwrap();
        serving.join().unwrap();
        assert_eq!(reports.recv().unwrap(), Report::Ended { error: None });
    }

    #[test]
    fn shares_a_camera_until_stopped() {
        // SAFETY: tests that read this variable all set it the same way.
        unsafe { std::env::set_var("YAPFAST_CAMERA_TEST_PATTERN", "1") };
        let listed = shareable();
        let camera = listed
            .iter()
            .find(|listed| listed.title == "Test pattern")
            .expect("the test pattern camera is listed");
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let job = Job::Share {
            effects: VideoFx::default(),
            source: camera.source.clone(),
            frames: frames.path().unwrap(),
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            include_audio_pid: None,
            enhanced_preview: false,
            hide_preview: false,
            replay_enabled: false,
            network: Default::default(),
        };
        let (input, mut feed) = std::io::pipe().unwrap();
        writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
        let (sender, reports) = std::sync::mpsc::channel();
        let serving = std::thread::spawn(move || {
            serve(Box::new(BufReader::new(input)), &mut |report| {
                sender.send(report).unwrap();
            });
        });
        assert_eq!(reports.recv().unwrap(), Report::Ready);
        assert_eq!(
            reports.recv_timeout(Duration::from_secs(5)).unwrap(),
            Report::Sharing {
                width: 640,
                height: 360
            }
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let size = loop {
            if let Some(size) = frames.take(|width, height, pixels| (width, height, pixels.len())) {
                break size;
            }
            assert!(Instant::now() < deadline, "no frame arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(size, (640, 360, 640 * 360 * 4));
        writeln!(feed, "stop").unwrap();
        serving.join().unwrap();
        assert_eq!(reports.recv().unwrap(), Report::Ended { error: None });
    }

    /// The portal picks where libwebrtc captures through it: in a Wayland
    /// session, and not on X11, as on XFCE, nor where no Wayland display is
    /// named, where libwebrtc captures through X11.
    #[test]
    fn the_portal_picks_only_in_a_wayland_session() {
        assert!(wayland_session(Some("wayland"), true));
        assert!(!wayland_session(Some("x11"), false));
        assert!(!wayland_session(Some("x11"), true));
        assert!(!wayland_session(Some("tty"), false));
        assert!(!wayland_session(None, true));
        assert!(!wayland_session(Some("wayland"), false));
    }

    #[test]
    fn a_screen_picture_survives_its_report_line() {
        let report = Report::Screen {
            id: 7,
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        let line = serde_json::to_string(&report).unwrap();
        assert!(line.contains(r#""rgba":"/wAA/wAA//8=""#), "{line}");
        assert_eq!(serde_json::from_str::<Report>(&line).unwrap(), report);
    }

    /// Takes a picture of each listed screen, as the share menu shows them.
    /// On Linux, X11 lists them: a private X server, as from `env -u
    /// WAYLAND_DISPLAY XDG_SESSION_TYPE=x11 xvfb-run`, with a window as the
    /// next test says.
    #[test]
    #[ignore = "needs a desktop where Yapfast lists what to share"]
    fn glances_at_the_listed_screens() {
        let screens: Vec<u64> = shareable()
            .into_iter()
            .filter_map(|listed| match listed.source {
                Source::Display(id) => Some(id),
                _ => None,
            })
            .collect();
        assert!(!screens.is_empty(), "no screen");
        let job = Job::Glance {
            screens: screens.clone(),
            width: 320,
            height: 180,
        };
        let (input, mut feed) = std::io::pipe().unwrap();
        writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
        let mut reports = vec![];
        serve(Box::new(BufReader::new(input)), &mut |report| {
            reports.push(report)
        });
        let pictured: Vec<u64> = reports
            .iter()
            .filter_map(|report| match report {
                Report::Screen {
                    id,
                    width,
                    height,
                    rgba,
                } => {
                    eprintln!("screen {id}: {width}x{height}");
                    assert!(*width <= 320 && *height <= 180);
                    assert_eq!(rgba.len(), (width * height * 4) as usize);
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(pictured, screens);
        assert_eq!(reports.last(), Some(&Report::Ended { error: None }));
    }

    /// Lists what there is to share, shares the first screen and the first
    /// window for a moment each, then switches from the screen to the window.
    /// Under Xvfb, as above, it needs a window with a title, and the
    /// `WM_STATE` and `_NET_WM_WINDOW_TYPE` a window manager would give it:
    /// without them libwebrtc's X11 capturer lists no window, or asks for a
    /// property X doesn't know and Xlib ends the process.
    #[test]
    #[ignore = "needs a desktop where Yapfast lists what to share"]
    fn shares_a_listed_screen_and_window() {
        let listed = shareable();
        eprintln!("{listed:#?}");
        let first = |window: bool| {
            listed
                .iter()
                .find(|listed| matches!(listed.source, Source::Window(_)) == window)
                .map(|listed| listed.source.clone())
        };
        let sources = [
            first(false).expect("no screen"),
            first(true).expect("no window"),
        ];
        for source in sources.clone() {
            let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
            let job = Job::Share {
                effects: VideoFx::default(),
                source: source.clone(),
                frames: frames.path().unwrap(),
                width: PREVIEW_WIDTH,
                height: PREVIEW_HEIGHT,
                fps: 30,
                effort: Effort::Light,
                hardware: false,
                include_audio_pid: None,
                enhanced_preview: false,
                hide_preview: false,
                replay_enabled: false,
                network: Default::default(),
            };
            let (input, mut feed) = std::io::pipe().unwrap();
            writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
            let (sender, reports) = std::sync::mpsc::channel();
            let serving = std::thread::spawn(move || {
                serve(Box::new(BufReader::new(input)), &mut |report| {
                    sender.send(report).unwrap();
                });
            });
            assert_eq!(reports.recv().unwrap(), Report::Ready);
            let sharing = reports.recv_timeout(Duration::from_secs(10)).unwrap();
            eprintln!("{source:?}: {sharing:?}");
            assert!(matches!(sharing, Report::Sharing { .. }), "{sharing:?}");
            // How much of the last picture isn't black, a second and a half
            // in: what's shared may still be drawing at first.
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut last = None;
            while Instant::now() < deadline {
                let taken = frames.take(|width, height, pixels| {
                    let lit = pixels.chunks_exact(4).filter(|pixel| pixel[..3] != [0; 3]);
                    (
                        width,
                        height,
                        lit.count() as f32 / (pixels.len() / 4).max(1) as f32,
                    )
                });
                last = taken.or(last);
                std::thread::sleep(Duration::from_millis(5));
            }
            let (width, height, lit) = last.expect("no frame arrived");
            eprintln!(
                "{source:?}: {width}x{height}, {:.0}% of it isn't black",
                lit * 100.0
            );
            writeln!(feed, "stop").unwrap();
            serving.join().unwrap();
            // The size may change as capture settles.
            let ended = reports
                .iter()
                .find(|report| !matches!(report, Report::Sharing { .. }));
            assert_eq!(ended, Some(Report::Ended { error: None }));
        }
        // Switching to the window while the screen is shared.
        let [screen, window] = sources;
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let job = Job::Share {
            effects: VideoFx::default(),
            source: screen,
            frames: frames.path().unwrap(),
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            include_audio_pid: None,
            enhanced_preview: false,
            hide_preview: false,
            replay_enabled: false,
            network: Default::default(),
        };
        let (input, mut feed) = std::io::pipe().unwrap();
        writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
        let (sender, reports) = std::sync::mpsc::channel();
        let serving = std::thread::spawn(move || {
            serve(Box::new(BufReader::new(input)), &mut |report| {
                sender.send(report).unwrap();
            });
        });
        assert_eq!(reports.recv().unwrap(), Report::Ready);
        let shared = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        let switch = Control::Switch(window.clone());
        writeln!(feed, "{}", serde_json::to_string(&switch).unwrap()).unwrap();
        // The screen's size may still settle first.
        let switched = loop {
            let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
            if report != shared {
                break report;
            }
        };
        eprintln!("{shared:?}, then {window:?}: {switched:?}");
        assert!(matches!(switched, Report::Sharing { .. }), "{switched:?}");
        assert_ne!(switched, shared);
        writeln!(feed, "stop").unwrap();
        serving.join().unwrap();
        // A window closed since it was listed.
        let frames = Frames::create(16, 16).unwrap();
        let gone = Job::Share {
            effects: VideoFx::default(),
            source: Source::Window(u64::MAX),
            frames: frames.path().unwrap(),
            width: 16,
            height: 16,
            fps: 1,
            effort: Effort::Light,
            hardware: false,
            include_audio_pid: None,
            enhanced_preview: false,
            hide_preview: false,
            replay_enabled: false,
            network: Default::default(),
        };
        let mut reports = Vec::new();
        let input = format!("{}\n", serde_json::to_string(&gone).unwrap());
        serve(Box::new(std::io::Cursor::new(input)), &mut |report| {
            reports.push(report);
        });
        assert_eq!(
            reports,
            [
                Report::Ready,
                Report::Ended {
                    error: Some("That screen or window is gone.".into())
                }
            ]
        );
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn desktop_cursor_visibility_filters_hidden_and_transparent_cursors() {
        use webrtc_sys::desktop_capturer::{cursor_bgra_has_visible_pixel, cursor_info_is_visible};
        const CURSOR_SHOWING: u32 = 0x0000_0001;
        const CURSOR_SUPPRESSED: u32 = 0x0000_0002;

        assert!(cursor_info_is_visible(true, CURSOR_SHOWING, true));
        assert!(!cursor_info_is_visible(false, CURSOR_SHOWING, true));
        assert!(!cursor_info_is_visible(true, 0, true));
        assert!(!cursor_info_is_visible(true, CURSOR_SUPPRESSED, true));
        assert!(!cursor_info_is_visible(true, CURSOR_SHOWING, false));

        let transparent = [
            255, 255, 255, 0, 10, 20, 30, 0, 40, 50, 60, 0, 70, 80, 90, 0,
        ];
        assert!(!cursor_bgra_has_visible_pixel(&transparent, 2, 2, 8));
        let mut visible = transparent;
        visible[15] = 255;
        assert!(cursor_bgra_has_visible_pixel(&visible, 2, 2, 8));
        assert!(!cursor_bgra_has_visible_pixel(&visible, 0, 2, 8));
        assert!(!cursor_bgra_has_visible_pixel(&visible, 2, 2, 4));
        assert!(!cursor_bgra_has_visible_pixel(&visible[..12], 2, 2, 8));
    }

    #[cfg(windows)]
    #[test]
    fn worker_drop_terminates_spawned_process() {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let mut child = Command::new("ping")
            .args(["-n", "31", "127.0.0.1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let process_job = ProcessJob::attach(&child);
        assert!(
            process_job.is_some(),
            "expected Job Object attachment to succeed"
        );
        let slot = WorkerSlot::acquire().unwrap();
        let stdin = Some(
            control_writer(
                child.stdin.take().unwrap(),
                "x".repeat(1024 * 1024),
                slot.clone(),
            )
            .unwrap(),
        );
        let pid = child.id();
        let worker = Worker {
            child: Arc::new(Mutex::new(child)),
            pid,
            stdin,
            slot,
            job: process_job,
        };
        register_worker_pid(pid, "test");
        let started = Instant::now();
        drop(worker);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "Worker::drop should be non-blocking (took {:?})",
            started.elapsed()
        );
        flush_worker_shutdowns(Duration::from_secs(2));
        // SAFETY: `OpenProcess` with `PROCESS_SYNCHRONIZE` and `WaitForSingleObject`
        // safely check whether `pid` has already exited, and we close the handle if opened.
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                let waited = WaitForSingleObject(handle, 0);
                let _ = windows::Win32::Foundation::CloseHandle(handle);
                assert_eq!(waited, WAIT_OBJECT_0, "worker pid {pid} remained active");
            }
        }
    }

    #[test]
    fn playout_pacer_smooths_jitter_spaces_bursts_and_resets_on_idle() {
        let t0 = Instant::now();
        let mut pacer = PlayoutPacer::new();

        // First frame displays immediately without waiting.
        assert_eq!(
            pacer.compute_wait(t0, Some(0), Some(t0), 0, true),
            Duration::ZERO
        );

        // Ramp smoothly across steady 60 FPS frames (1500 ticks = 16.667 ms).
        let mut last_pub = t0;
        for i in 1u32..=20 {
            let ts = i * 1500;
            let rx = t0 + Duration::from_micros(u64::from(i) * 16_667);
            let now = last_pub.max(rx);
            let wait = pacer.compute_wait(now, Some(ts), Some(rx), 2, true);
            last_pub = now + wait;
        }
        assert_eq!(pacer.current_delay_ms(), 35);

        // A 28 ms network jitter spike is absorbed by the 35 ms buffer instead of stalling.
        let spike_rx = t0 + Duration::from_micros(21 * 16_667 + 28_000);
        let wait_spike = pacer.compute_wait(spike_rx, Some(21 * 1500), Some(spike_rx), 0, true);
        assert!(
            wait_spike >= Duration::from_millis(5),
            "buffer should absorb 28 ms spike cleanly (wait={wait_spike:?})"
        );
        assert!(
            pacer.target_delay_ms() >= 40,
            "target delay should expand on jitter spike (got {} ms)",
            pacer.target_delay_ms()
        );

        // After a long static screen pause (>250 ms), anchor resets with 0 ms wait.
        let t_pause = last_pub + Duration::from_millis(400);
        assert_eq!(
            pacer.compute_wait(t_pause, Some(100_000), Some(t_pause), 0, true),
            Duration::ZERO
        );

        // A burst released together right after a pause is spaced smoothly, not dumped at 0 ms.
        let burst_rx = t_pause + Duration::from_micros(200);
        let burst_wait = pacer.compute_wait(
            t_pause + Duration::from_millis(1),
            Some(101_500),
            Some(burst_rx),
            8,
            true,
        );
        assert!(
            burst_wait >= Duration::from_millis(8) && burst_wait <= Duration::from_millis(18),
            "burst catch-up should pace smoothly instead of dumping (wait={burst_wait:?})"
        );

        // High backlog bypasses pacing so the receive channel never overflows.
        assert_eq!(
            pacer.compute_wait(
                t_pause + Duration::from_millis(15),
                Some(103_000),
                Some(burst_rx),
                PLAYOUT_BYPASS_PENDING,
                true,
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn playout_pacer_keeps_a_burst_in_reserve_then_returns_to_low_latency() {
        for fps in [30u32, 60] {
            let start = Instant::now();
            let mut last = start;
            let mut pacer = PlayoutPacer::new();
            let burst = fps * 2 / 5;
            let at =
                |frame: u32| start + Duration::from_secs_f64(f64::from(frame) / f64::from(fps));
            for frame in 0..fps * 30 {
                let delivery = if (fps..fps * 6).contains(&frame) {
                    fps + ((frame - fps) / burst + 1) * burst - 1
                } else {
                    frame
                };
                let rx = at(delivery);
                let now = last.max(rx);
                let ts = (u32::MAX - 180_000).wrapping_add(frame * (90_000 / fps));
                let wait =
                    pacer.compute_wait(now, Some(ts), Some(rx), (delivery - frame) as usize, true);
                let published = now + wait;
                if frame >= fps * 2 {
                    let step = published.duration_since(last);
                    assert!(
                        step > Duration::from_millis(10) && step < Duration::from_millis(50),
                        "{fps} fps frame {frame} interval {step:?}"
                    );
                }
                if frame == fps * 5 {
                    assert!((350..=480).contains(&pacer.current_delay_ms()));
                }
                last = published;
            }
            assert!(last.saturating_duration_since(at(fps * 30 - 1)) < Duration::from_millis(45));
        }
    }

    #[test]
    fn playout_pacer_reanchors_after_frame_threaded_startup_fill() {
        let t0 = Instant::now();
        let mut pacer = PlayoutPacer::new();
        // Frame 0 drained synchronously at startup.
        assert_eq!(
            pacer.compute_wait(t0, Some(0), Some(t0), 0, true),
            Duration::ZERO
        );
        // Frame 1 emerges 50 ms later after 3 frame-thread worker slots fill.
        let rx1 = t0 + Duration::from_micros(16_667);
        let now1 = t0 + Duration::from_millis(67);
        assert_eq!(
            pacer.compute_wait(now1, Some(1500), Some(rx1), 0, true),
            Duration::ZERO
        );
        // Frame 2 arrives 16.667 ms after frame 1 and gets paced instead of staying forever late.
        let rx2 = t0 + Duration::from_micros(33_333);
        let now2 = now1 + Duration::from_micros(16_667);
        let wait2 = pacer.compute_wait(now2, Some(3000), Some(rx2), 0, true);
        assert!(
            wait2 >= Duration::from_millis(1),
            "frame 2 should ramp pacing after startup re-anchor (wait={wait2:?})"
        );
    }

    #[test]
    fn recovered_escalator_throttles_soft_pli_and_escalates_to_fir() {
        let t0 = Instant::now();
        let mut esc = RecoveredEscalator::default();
        assert_eq!(esc.on_picture(t0, false), (false, false));
        // Entry triggers one soft PLI, then suppresses spam inside 450 ms window.
        assert_eq!(esc.on_picture(t0, true), (true, false));
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(16), true),
            (false, false)
        );
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(449), true),
            (false, false)
        );
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(450), true),
            (true, false)
        );
        // Continuous recovery >= 2 s escalates to non-gating FIR nudge every 2 s.
        assert_eq!(
            esc.on_picture(t0 + Duration::from_secs(2), true),
            (false, true)
        );
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(2450), true),
            (true, false)
        );
        assert_eq!(
            esc.on_picture(t0 + Duration::from_secs(4), true),
            (false, true)
        );
        // A clean IDR frame clears escalation state.
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(4050), false),
            (false, false)
        );
        assert_eq!(
            esc.on_picture(t0 + Duration::from_millis(4100), true),
            (true, false)
        );
    }

    #[test]
    fn watch_stall_monitor_escalates_three_stages_and_ignores_idle_stream() {
        let t0 = Instant::now();
        let mut monitor = WatchStallMonitor::new(t0, (10, 20, 0));

        // Idle static stream: no video packets, no audio, no errors, no decoder feeds -> no trigger.
        assert_eq!(
            monitor.poll(t0 + Duration::from_secs(60), true, 0, (10, 20, 0)),
            None
        );

        // After a long static screen (60 s), packet loss / arriving video must start the
        // stall clock at t_static and step cleanly through Stage 1 -> Stage 2 -> Stage 3
        // instead of jumping straight to Stage 3.
        let t_static = t0 + Duration::from_secs(60);
        assert_eq!(
            monitor.poll(t_static, true, 0, (15, 20, 0)),
            None,
            "first suspected tick only starts the stall clock"
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(650), true, 0, (18, 20, 0)),
            None
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(700), true, 0, (20, 20, 0)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(2300), true, 0, (25, 20, 0)),
            None
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(2400), true, 0, (30, 20, 0)),
            Some(StallAction::ResetPipeline)
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_secs(6), true, 0, (40, 20, 0)),
            Some(StallAction::ReconnectWatch)
        );

        // Delivering a picture resets all recovery stages cleanly.
        let t1 = t_static + Duration::from_secs(13);
        monitor.note_picture(t1, (40, 20, 0));
        assert_eq!(
            monitor.poll(t1, true, 5, (40, 20, 0)),
            None,
            "decoder Ok(None) stall starts at t1"
        );
        assert_eq!(
            monitor.poll(t1 + Duration::from_millis(700), true, 5, (40, 20, 0)),
            Some(StallAction::RequestKeyframe)
        );

        // A single isolated transport error on a static screen with flowing audio nudges
        // Stage 1 only and must NOT tear down the stream via ResetPipeline or ReconnectWatch.
        let t2 = t1 + Duration::from_secs(10);
        monitor.note_picture(t2, (50, 100, 0));
        assert_eq!(monitor.poll(t2, true, 0, (50, 110, 0)), None);
        assert_eq!(
            monitor.poll(t2 + Duration::from_millis(1500), true, 0, (50, 160, 1)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t2 + Duration::from_secs(4), true, 0, (50, 210, 1)),
            None
        );
        assert_eq!(
            monitor.poll(t2 + Duration::from_secs(10), true, 0, (50, 310, 1)),
            None
        );

        // Sustained transport errors (`errors_delta >= 3`) without video DO escalate
        // through RequestKeyframe -> ResetPipeline -> ReconnectWatch.
        let t2b = t2 + Duration::from_secs(12);
        monitor.note_picture(t2b, (50, 310, 1));
        assert_eq!(monitor.poll(t2b, true, 0, (50, 320, 2)), None);
        assert_eq!(
            monitor.poll(t2b + Duration::from_millis(1500), true, 0, (50, 360, 4)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t2b + Duration::from_secs(4), true, 0, (50, 420, 4)),
            Some(StallAction::ResetPipeline)
        );
        assert_eq!(
            monitor.poll(t2b + Duration::from_secs(10), true, 0, (50, 520, 4)),
            Some(StallAction::ReconnectWatch)
        );

        // When Discord marks the stream as paused, no false reconnect occurs even with traffic.
        let t3 = t2b + Duration::from_secs(20);
        monitor.set_paused(true, (50, 520, 4));
        assert_eq!(
            monitor.poll(t3 + Duration::from_secs(15), true, 3, (80, 700, 9)),
            None
        );
        // Unpausing starts with a fresh baseline and requires a full video stall before Stage 1.
        monitor.set_paused(false, (80, 700, 9));
        assert_eq!(
            monitor.poll(t3 + Duration::from_secs(16), true, 0, (85, 710, 9)),
            None
        );
        assert_eq!(
            monitor.poll(
                t3 + Duration::from_secs(16) + Duration::from_millis(700),
                true,
                0,
                (90, 720, 9)
            ),
            Some(StallAction::RequestKeyframe)
        );

        // Audio during a static screen must not age the timer for a new video stall.
        let t4 = t3 + Duration::from_secs(30);
        monitor.note_picture(t4, (90, 720, 9));
        assert_eq!(monitor.poll(t4, true, 0, (90, 730, 9)), None);
        assert_eq!(
            monitor.poll(t4 + Duration::from_millis(1500), true, 0, (90, 780, 9)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t4 + Duration::from_secs(4), true, 0, (91, 810, 9)),
            None
        );
        assert_eq!(
            monitor.poll(
                t4 + Duration::from_secs(4) + Duration::from_millis(700),
                true,
                0,
                (95, 860, 10)
            ),
            Some(StallAction::RequestKeyframe)
        );

        // Before the first decoded picture (`shown == false`), incoming audio without video
        // must also escalate instead of staying stuck on the loading spinner forever.
        let t5 = t4 + Duration::from_secs(20);
        let mut startup = WatchStallMonitor::new(t5, (0, 0, 0));
        assert_eq!(startup.poll(t5, false, 0, (0, 10, 0)), None);
        assert_eq!(
            startup.poll(t5 + Duration::from_millis(1500), false, 0, (0, 50, 0)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            startup.poll(t5 + Duration::from_secs(4), false, 0, (0, 120, 0)),
            Some(StallAction::ResetPipeline)
        );
        assert_eq!(
            startup.poll(t5 + Duration::from_secs(10), false, 0, (0, 250, 0)),
            Some(StallAction::ReconnectWatch)
        );

        // Clean static screen with flowing audio and zero errors must nudge once (Stage 1)
        // without triggering ResetPipeline or ReconnectWatch every 10 seconds.
        let t6 = t5 + Duration::from_secs(20);
        monitor.note_picture(t6, (100, 300, 0));
        assert_eq!(monitor.poll(t6, true, 0, (100, 310, 0)), None);
        assert_eq!(
            monitor.poll(t6 + Duration::from_millis(1500), true, 0, (100, 360, 0)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t6 + Duration::from_secs(4), true, 0, (100, 420, 0)),
            None
        );
        assert_eq!(
            monitor.poll(t6 + Duration::from_secs(25), true, 0, (100, 900, 0)),
            None
        );
    }

    #[test]
    fn pending_keyframe_survives_encoder_eagain_and_non_keyframe_output() {
        let mut pending = false;
        // Request arrives, encoder returns Ok(None) (e.g. AMF EAGAIN) -> stays pending.
        assert!(begin_pending_keyframe(&mut pending, true, false));
        finish_pending_keyframe(&mut pending, None);
        assert!(pending);
        // Next frame emits a buffered P-frame -> still pending.
        assert!(begin_pending_keyframe(&mut pending, false, false));
        finish_pending_keyframe(&mut pending, Some(false));
        assert!(pending);
        // Once encoder actually produces an IDR -> cleared.
        assert!(begin_pending_keyframe(&mut pending, false, false));
        finish_pending_keyframe(&mut pending, Some(true));
        assert!(!pending);
        // Subsequent normal frame doesn't ask for a keyframe.
        assert!(!begin_pending_keyframe(&mut pending, false, false));
    }

    #[test]
    fn scale_i420_into_reuses_buffer_across_same_size_frames() {
        let mut src = I420Buffer::new(16, 16);
        let mut scratch: Option<I420Buffer> = None;

        // Equal size passes straight through without touching `scratch`.
        let same = scale_i420_into(&mut src, &mut scratch, 16, 16);
        assert_eq!((same.width(), same.height()), (16, 16));
        assert!(scratch.is_none());

        // Downscaling allocates `scratch` once and keeps the same backing buffer across frames.
        src.data_mut().0.fill(190);
        let first_ptr = scale_i420_into(&mut src, &mut scratch, 8, 8)
            .data()
            .0
            .as_ptr();
        src.data_mut().0.fill(90);
        let second = scale_i420_into(&mut src, &mut scratch, 8, 8);
        assert_eq!(second.data().0.as_ptr(), first_ptr);
        assert!(second.data().0.iter().all(|&luma| luma.abs_diff(90) <= 1));

        // Dimension changes replace `scratch` cleanly.
        let resized = scale_i420_into(&mut src, &mut scratch, 4, 4);
        assert_eq!((resized.width(), resized.height()), (4, 4));
    }

    #[test]
    fn av1_decode_errors_escalate_immediately_to_hard_pli_instead_of_soft_pli() {
        assert!(!allows_soft_pli_on_decode_error(Codec::Av1));
        assert!(allows_soft_pli_on_decode_error(Codec::H264));
        assert!(allows_soft_pli_on_decode_error(Codec::H265));
    }

    #[test]
    fn submitted_meta_stays_balanced_across_corrupt_and_eagain_errors() {
        let t0 = Instant::now();
        let meta = |ts: u32| FrameMeta {
            timestamp: ts,
            received_at: t0,
            keyframe: false,
            keyframe_gen: 1,
        };
        let mut queue = VecDeque::new();
        push_submitted_meta(&mut queue, meta(10));
        push_submitted_meta(&mut queue, meta(20));

        // Corrupt frame with accepted input (`-4`): pushes incoming (30) and pops drained (10) -> [20, 30].
        let in_flight = reconcile_submitted_meta_on_decode_error(&mut queue, meta(30), true, false);
        assert_eq!(in_flight, 2);
        assert_eq!(
            queue.iter().map(|m| m.timestamp).collect::<Vec<_>>(),
            vec![20, 30]
        );

        // Corrupt frame with `input_pending = true` (`-5`, EAGAIN): pops drained (20), does NOT push (40) -> [30].
        let in_flight = reconcile_submitted_meta_on_decode_error(&mut queue, meta(40), true, true);
        assert_eq!(in_flight, 1);
        assert_eq!(
            queue.iter().map(|m| m.timestamp).collect::<Vec<_>>(),
            vec![30]
        );

        // Non-corrupt send failure (`-1`): leaves queue untouched -> [30].
        let in_flight =
            reconcile_submitted_meta_on_decode_error(&mut queue, meta(50), false, false);
        assert_eq!(in_flight, 1);
        assert_eq!(
            queue.iter().map(|m| m.timestamp).collect::<Vec<_>>(),
            vec![30]
        );
    }

    #[test]
    fn replay_buffer_caps_bytes_and_starts_snapshot_at_keyframe() {
        let mut buf = ReplayBuffer::with_max_bytes(400);
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();
        // Leading non-keyframe is ignored until a keyframe arrives.
        buf.push_video(Codec::Vp8, false, t0, 0, &[1u8; 64]);
        assert!(buf.frames.is_empty());

        // Three GOPs of 150 bytes each (100B keyframe + 50B delta) exceed the 400B cap,
        // forcing eviction of GOP 0 while keeping GOP 1 + GOP 2 cleanly starting at a keyframe.
        buf.push_video(Codec::Vp8, true, t0, 0, &[0xA0; 100]);
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(33),
            3_000,
            &[0xA1; 50],
        );
        buf.push_video(
            Codec::Vp8,
            true,
            t0 + Duration::from_millis(66),
            6_000,
            &[0xB0; 100],
        );
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(100),
            9_000,
            &[0xB1; 50],
        );
        buf.push_video(
            Codec::Vp8,
            true,
            t0 + Duration::from_millis(133),
            12_000,
            &[0xC0; 100],
        );
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(166),
            15_000,
            &[0xC1; 50],
        );

        assert!(buf.bytes <= 400);
        assert!(buf.frames.front().unwrap().keyframe);
        let snap = buf.snapshot(1280, 720, &audio).expect("snapshot");
        assert!(snap.video[0].keyframe);
        assert_eq!(snap.video[0].pts_ms, 0);
        assert_eq!(snap.video[0].data[0], 0xB0);
        assert_eq!(snap.video.len(), 4);
    }

    #[cfg(windows)]
    #[test]
    fn replay_conversation_at_seven_fps_is_mixed_before_remux() {
        use crate::media_fx::{Action, Preferences};
        use yapfast_discord::opus;
        let start = Instant::now() - Duration::from_secs(42);
        let cutoff = start + Duration::from_secs(40);
        let mut p = Preferences::default();
        p.video.enabled = true;
        p.video.light = 55;
        p.video.fps = 7;
        p.studio.enabled = true;
        p.studio.tone = 1150;
        p.call.mic = true;
        p.call.people = true;
        p.call.echo = true;
        let mut bus = crate::call_fx::Bus::default();
        bus.reset();
        bus.configure(p, true, true);
        bus.history.game_since(start);
        p.call.monitor_echo = true;
        p.call.monitor_self = true;
        bus.configure(p, true, true);
        bus.act(Action::Preview(4));
        bus.act(Action::Relay(50101));
        let mut spool = ReplayBuffer::default();
        let audio = ReplayAudioBuffer::default();
        let mut enc = Encoder::new(Codec::H264, 320, 180, 7, 1000, Effort::Light, false).unwrap();
        let mut fx = effects::Filter::new(30, p.video);
        for frame in 0..287 {
            let at = start + Duration::from_secs_f64(frame as f64 / 7.);
            let pic = effects::tests::chart(320, 180, frame);
            let filtered = fx.run(&pic);
            let encoded = enc
                .encode_i420(&filtered, frame as u64, frame % 35 == 0)
                .unwrap()
                .unwrap();
            spool.push_video(
                Codec::H264,
                encoded.keyframe,
                at,
                (frame * 90000 / 7) as u32,
                encoded.data,
            );
        }
        let samples = |hz: f32| -> [f32; 1920] {
            std::array::from_fn(|i| {
                0.14 * (std::f32::consts::TAU * hz * (i / 2) as f32 / 48000.).sin()
            })
        };
        let a = samples(450.).map(|x| (x * 32767.) as i16);
        let b = samples(700.).map(|x| (x * 32767.) as i16);
        let game = samples(250.);
        let mut opus = opus::Encoder::new(2, opus::Application::Audio, 128000).unwrap();
        let mut packet = [0; 4000];
        for i in 0..2050 {
            let at = start + Duration::from_millis(i * 20);
            let sec = i / 50;
            if i == 1250 {
                bus.act(Action::Censor(true));
            }
            if i == 1300 {
                bus.act(Action::Censor(false));
            }
            crate::volume::mute("50102", sec == 23);
            let mut mic = if sec == 5 || sec >= 40 {
                samples(1500.)
            } else if sec == 25 {
                samples(1700.)
            } else {
                samples(950.)
            };
            let active = matches!(sec, 5 | 10 | 20 | 23 | 25 | 39 | 40);
            if active {
                if sec < 20 {
                    bus.hear(&[(50101, &a)], at);
                } else {
                    bus.hear(&[(50101, &a), (50102, &b)], at);
                }
            }
            bus.send(&mut mic, active, at);
            let mut local = [0i16; 1920];
            bus.preview(&mut local);
            if i == 0 {
                assert!(local.iter().any(|v| *v != 0));
            }
            let size = opus.encode_float(&game, &mut packet).unwrap();
            audio.push_at(at, 112, (i * 960) as u32, &packet[..size]);
        }
        crate::volume::mute("50102", false);
        let transfer = bus.history.snapshot(cutoff).publish().unwrap();
        let plan = spool.plan_until(320, 180, &audio, Some(&transfer)).unwrap();
        let origin = plan.entries[0].received_at;
        assert_eq!(origin, start + Duration::from_secs(10));
        let snap = plan.mix_call(Some(transfer)).unwrap();
        assert!(snap.duration_ms.abs_diff(30000) <= 3);
        assert!((210..=211).contains(&snap.video.len()));
        let mut decoder = crate::decode::Decoder::new(Codec::H264).unwrap();
        let mut peaks = Vec::new();
        for frame in &snap.video {
            let pic = decoder.decode(&frame.data).unwrap().unwrap();
            let y = pic.i420().y;
            let row = &y[30 * pic.i420().strides[0] as usize..][..320];
            let peak_x = row
                .iter()
                .enumerate()
                .max_by_key(|(_, v)| **v)
                .map(|(x, _)| x)
                .unwrap();
            peaks.push(peak_x);
            assert!(y.iter().copied().max().unwrap() < 179);
        }
        assert!(peaks.windows(2).filter(|p| p[0] != p[1]).count() > 100);
        let mut decoder = opus::Decoder::new(2).unwrap();
        let mut pcm = [0i16; 1920];
        let mut decoded = Vec::new();
        for packet in &snap.audio {
            let n = decoder.decode(&packet.data, &mut pcm, false).unwrap();
            decoded.extend_from_slice(&pcm[..n * 2]);
        }
        assert_conversation(&decoded);
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_replay_clip(snap, dir.path().join("conversation")).unwrap();
        assert!(path.is_file());
        // Optional independent decoder. No fixture ever opens a media device.
        if let Some(tool) = std::env::var_os("YAPFAST_TEST_FFMPEG") {
            let decode = |args: &[&str]| {
                let output = std::process::Command::new(&tool)
                    .args(["-nostdin", "-loglevel", "error", "-i"])
                    .arg(&path)
                    .args(args)
                    .arg("pipe:1")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success() && output.stderr.is_empty(),
                    "failed to decode {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                output.stdout
            };
            let bytes = decode(&["-vn", "-ac", "2", "-ar", "48000", "-f", "s16le"]);
            let samples: Vec<_> = bytes
                .chunks_exact(2)
                .map(|p| i16::from_le_bytes([p[0], p[1]]))
                .collect();
            assert!(samples.len().abs_diff(30 * 96000) < 2 * 1920);
            assert_conversation(&samples);
            let raw = decode(&["-an", "-vsync", "0", "-pix_fmt", "gray", "-f", "rawvideo"]);
            let frames: Vec<_> = raw.chunks_exact(320 * 180).collect();
            assert!((209..=211).contains(&frames.len()));
            for i in [0, 104, 204] {
                assert_ne!(frames[i], frames[i + 3]);
            }
        }
    }

    #[cfg(windows)]
    fn assert_conversation(pcm: &[i16]) {
        let level = |sec: usize, hz: f32| {
            let mut a = 0.;
            let mut b = 0.;
            let start = 96000 * sec + 9600;
            for (i, &v) in pcm[start..start + 19200].iter().step_by(2).enumerate() {
                let p = std::f32::consts::TAU * hz * i as f32 / 48000.;
                a += v as f32 * p.sin();
                b += v as f32 * p.cos();
            }
            a.hypot(b) / 9600.
        };
        for (s, tones) in [
            (0, [1, 1, 0, 1, 0]),
            (4, [1, 0, 0, 0, 0]),
            (10, [1, 1, 1, 1, 0]),
            (13, [1, 1, 0, 1, 0]),
            (15, [1, 1, 1, 0, 1]),
            (29, [1, 1, 1, 1, 0]),
        ] {
            for (hz, expected) in [250., 450., 700., 950., 1150.].into_iter().zip(tones) {
                let amp = level(s, hz);
                assert!(
                    if expected == 1 {
                        amp > 400.
                    } else {
                        amp < 110.
                    },
                    "at {s} frequency {hz}, amplitude {amp}"
                );
            }
            for hz in [1500., 1700.] {
                assert!(level(s, hz) < 95.);
            }
        }
        // The participant stops after one second. The digital relay must not
        // appear in the call contribution for the following 800 ms.
        assert!(level(1, 450.) < 90.);
    }

    #[cfg(windows)]
    #[test]
    fn partial_sources_silent_short_history_retry_and_old_layout_defaults() {
        use crate::media_fx::{CallFx, Preferences};
        use yapfast_discord::opus;
        // Old settings JSON without media_fx fields must leave plugins off and game-only default.
        let old: Preferences = serde_json::from_str("{}").unwrap();
        assert!(!old.video.enabled && !old.studio.enabled && !old.call.echo);
        assert!(old.call.game && !old.call.mic && !old.call.people && !old.call.chosen);

        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now() - Duration::from_secs(5);
        let cutoff = start + Duration::from_secs(3);
        let mut enc = Encoder::new(Codec::H264, 320, 180, 30, 800, Effort::Light, false).unwrap();
        let mut spool = ReplayBuffer::default();
        for frame in 0..90 {
            let at = start + Duration::from_secs_f64(frame as f64 / 30.);
            let pic = effects::tests::chart(320, 180, frame);
            let encoded = enc
                .encode_i420(&pic, frame as u64, frame % 30 == 0)
                .unwrap()
                .unwrap();
            spool.push_video(
                Codec::H264,
                encoded.keyframe,
                at,
                frame as u32 * 3000,
                encoded.data,
            );
        }
        let tone = |hz: f32| -> [f32; 960] {
            std::array::from_fn(|i| 0.25 * (std::f32::consts::TAU * hz * i as f32 / 48000.).sin())
        };
        let energy = |pcm: &[i16], hz: f32| -> f32 {
            let (mut s, mut c) = (0f32, 0f32);
            for (i, &v) in pcm.iter().step_by(2).enumerate() {
                let p = std::f32::consts::TAU * hz * i as f32 / 48000.;
                s += v as f32 * p.sin();
                c += v as f32 * p.cos();
            }
            s.hypot(c) / (pcm.len().max(2) / 2) as f32
        };
        let mut opus = opus::Encoder::new(2, opus::Application::Audio, 128000).unwrap();
        let mut pkt = [0u8; 4000];
        let game_buf = ReplayAudioBuffer::default();
        for i in 0..150 {
            let at = start + Duration::from_millis(i * 20);
            let g: [f32; 1920] = std::array::from_fn(|j| {
                0.22 * (std::f32::consts::TAU * 300. * (j / 2) as f32 / 48000.).sin()
            });
            let n = opus.encode_float(&g, &mut pkt).unwrap();
            game_buf.push_at(at, 11, (i * 960) as u32, &pkt[..n]);
        }
        let decode_all = |snap: &ReplaySnapshot| -> Vec<i16> {
            let mut dec = opus::Decoder::new(2).unwrap();
            let mut out = [0i16; 1920];
            let mut pcm = Vec::new();
            for s in &snap.audio {
                let n = dec.decode(&s.data, &mut out, false).unwrap();
                pcm.extend_from_slice(&out[..n * 2]);
            }
            pcm
        };
        // Short history + mic-only, voices-only, stream-only, fully silent.
        for (name, call, expect_game, expect_mic, expect_voice) in [
            (
                "mic_only",
                CallFx {
                    game: false,
                    mic: true,
                    people: false,
                    chosen: true,
                    ..Default::default()
                },
                false,
                true,
                false,
            ),
            (
                "voices_only",
                CallFx {
                    game: false,
                    mic: false,
                    people: true,
                    chosen: true,
                    ..Default::default()
                },
                false,
                false,
                true,
            ),
            (
                "stream_only",
                CallFx {
                    game: true,
                    mic: false,
                    people: false,
                    chosen: true,
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            (
                "silent",
                CallFx {
                    game: false,
                    mic: false,
                    people: false,
                    chosen: true,
                    ..Default::default()
                },
                false,
                false,
                false,
            ),
        ] {
            let mut hist = crate::conversation::History::default();
            hist.configure(true, call);
            if call.game {
                hist.game_since(start);
            }
            // Place a burst at +1.0s (well inside the 3s short clip) to check alignment offset.
            // Use integer cycles per 20 ms block (600 Hz = 12, 950 Hz = 19) so blocks stay phase-coherent.
            for i in 50..100 {
                let at = start + Duration::from_millis(i * 20);
                if call.mic {
                    hist.push(at, true, &tone(600.));
                }
                if call.people {
                    hist.push(at, false, &tone(950.));
                }
            }
            let transfer = hist.snapshot(cutoff).publish().unwrap();
            let plan = spool
                .plan_until(320, 180, &game_buf, Some(&transfer))
                .unwrap();
            let snap = plan.mix_call(Some(transfer)).unwrap();
            let pcm = decode_all(&snap);
            assert_eq!(energy(&pcm, 300.) > 150., expect_game, "{name} game");
            assert_eq!(energy(&pcm, 600.) > 150., expect_mic, "{name} mic");
            assert_eq!(energy(&pcm, 950.) > 150., expect_voice, "{name} people");
            if expect_mic && !pcm.is_empty() {
                // First energetic 20ms block must land near 1.0s within 1 frame (33ms) + 20ms.
                let first_block = pcm
                    .chunks_exact(1920)
                    .position(|c| energy(c, 600.) > 500.)
                    .unwrap();
                let ms = first_block * 20;
                assert!(ms.abs_diff(1000) <= 53, "mic offset {ms}ms");
            }
        }
        // Consecutive saves + injected write failure preserves earlier file.
        let base = dir.path().join("retry_clip");
        let (first, _) = write_replay_clip_bytes(b"ok-first", "mp4", 1000, &base, None, 9).unwrap();
        assert!(
            write_replay_clip_bytes(
                b"bad",
                "mp4",
                1000,
                &base,
                Some(std::io::ErrorKind::PermissionDenied),
                9
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"ok-first");
        let (second, _) =
            write_replay_clip_bytes(b"ok-second", "mp4", 1000, &base, None, 9).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"ok-first");
        assert_eq!(std::fs::read(&second).unwrap(), b"ok-second");
    }

    #[test]
    fn replay_buffer_trims_old_packets_and_aligns_audio() {
        let mut buf = ReplayBuffer::default();
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();
        // Push 40s of 5s GOPs with H.264 SPS/PPS on the first keyframe only.
        let sps_pps_idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80, 0, 0, 0, 1,
            0x65, 0x88, 0x84,
        ];
        let idr_only = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        let p_frame = [0, 0, 0, 1, 0x41, 0x9a, 0x22];

        for sec in 0..=40u64 {
            let at = t0 + Duration::from_secs(sec);
            let rtp = (sec * 90_000) as u32;
            let keyframe = sec % 5 == 0;
            let payload: &[u8] = if sec == 0 {
                &sps_pps_idr
            } else if keyframe {
                &idr_only
            } else {
                &p_frame
            };
            buf.push_video(Codec::H264, keyframe, at, rtp, payload);
            audio.push_at(at, 42, (sec * 48_000) as u32, &[0xFC, 0xFF, 0xFE]);
        }

        let snap = buf.snapshot(1920, 1080, &audio).expect("snapshot");
        assert!(snap.video[0].keyframe);
        assert!(snap.duration_ms >= 30_000 && snap.duration_ms <= 36_000);
        assert!(
            !snap.extra_params.is_empty(),
            "cached SPS/PPS preserved after GOP 0 evicted"
        );
        assert!(!snap.audio.is_empty());
        assert!(
            snap.audio
                .iter()
                .all(|a| a.pts_ms <= snap.duration_ms + 200)
        );
    }

    #[test]
    fn replay_buffer_preserves_av1_sequence_header_after_gop_eviction() {
        let mut buf = ReplayBuffer::default();
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();
        // OBU_SEQUENCE_HEADER (type 1, has_size_field=1 -> 0x0a, size=3, payload=3 bytes)
        // followed by a minimal OBU_FRAME (type 6, has_size_field=1 -> 0x32, size=2).
        let seq_and_key = [0x0a, 0x03, 0x11, 0x22, 0x33, 0x32, 0x02, 0xaa, 0xbb];
        let key_no_seq = [0x32, 0x02, 0xcc, 0xdd];
        let delta = [0x32, 0x02, 0xee, 0xff];

        buf.push_video_sized(Codec::Av1, 1920, 1080, true, t0, 0, &seq_and_key);
        buf.push_video_sized(
            Codec::Av1,
            1920,
            1080,
            false,
            t0 + Duration::from_secs(1),
            90_000,
            &delta,
        );
        // GOP 1 at t+5s omits the sequence header; once video advances past t+35s,
        // GOP 0 is evicted because GOP 1 alone preserves >= 30s of history.
        buf.push_video_sized(
            Codec::Av1,
            1920,
            1080,
            true,
            t0 + Duration::from_secs(5),
            5 * 90_000,
            &key_no_seq,
        );
        buf.push_video_sized(
            Codec::Av1,
            1920,
            1080,
            false,
            t0 + Duration::from_secs(36),
            36 * 90_000,
            &delta,
        );

        let snap = buf.snapshot(0, 0, &audio).expect("AV1 snapshot");
        assert_eq!((snap.width, snap.height), (1920, 1080));
        assert!(snap.video[0].keyframe);
        assert!(
            yapfast_discord::rtp::av1_has_sequence_header(&snap.video[0].data),
            "cached AV1 OBU_SEQUENCE_HEADER must be prepended to evicted-GOP keyframes"
        );
        assert!(snap.video[0].data.ends_with(&key_no_seq));
        let (ext, webm) = crate::mux::mux_for_codec(&crate::mux::MuxInput {
            codec: crate::mux::VideoCodec::Av1,
            width: snap.width,
            height: snap.height,
            video: &snap.video,
            audio_channels: 2,
            audio: &snap.audio,
            extra_params: None,
        })
        .expect("mux AV1 replay clip");
        assert_eq!(ext, "webm");
        assert_eq!(&webm[..4], &[0x1A, 0x45, 0xDF, 0xA3]);
    }

    #[test]
    fn replay_buffer_resets_cleanly_on_resolution_change() {
        let mut buf = ReplayBuffer::default();
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();
        let kf_720 = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x11,
        ];
        let kf_1080 = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xcf, 0, 0, 0, 1, 0x65, 0x22,
        ];
        let delta = [0, 0, 0, 1, 0x41, 0x9a, 0x22];

        buf.push_video_sized(Codec::H264, 1280, 720, true, t0, 0, &kf_720);
        buf.push_video_sized(
            Codec::H264,
            1280,
            720,
            false,
            t0 + Duration::from_millis(33),
            3_000,
            &delta,
        );
        // Resolution changes to 1920x1080 on a new keyframe (e.g. window resize / source switch).
        buf.push_video_sized(
            Codec::H264,
            1920,
            1080,
            true,
            t0 + Duration::from_millis(66),
            6_000,
            &kf_1080,
        );
        buf.push_video_sized(
            Codec::H264,
            1920,
            1080,
            false,
            t0 + Duration::from_millis(100),
            9_000,
            &delta,
        );

        let snap = buf.snapshot(1280, 720, &audio).expect("resized snapshot");
        assert_eq!((snap.width, snap.height), (1920, 1080));
        assert_eq!(snap.video.len(), 2);
        assert!(snap.video[0].keyframe);
        assert_eq!(snap.video[0].data, kf_1080);
    }

    #[test]
    fn sink_save_clip_remuxes_own_share_with_and_without_audio() {
        use crate::video::{Next, Video};
        use yapfast_discord::opus;

        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: true,
            hide_preview: true,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(true),
        };

        let (width, height) = (160u32, 96u32);
        let mut enc = Encoder::new(Codec::H264, width, height, 30, 400, Effort::Fastest, false)
            .expect("x264 encoder");
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let t0 = Instant::now();
        for i in 0..6u64 {
            for px in rgba.chunks_exact_mut(4) {
                px[0] = (30 + i as u8 * 30).min(240);
                px[1] = 90;
                px[2] = 180;
                px[3] = 255;
            }
            let (enc_w, enc_h) = enc.size();
            if let Some(frame) = enc.encode(&rgba, i * 3_000, i == 0).unwrap() {
                sink.replay.push_video(
                    Codec::H264,
                    enc_w,
                    enc_h,
                    frame.keyframe,
                    t0 + Duration::from_millis(i * 33),
                    (i * 3_000) as u32,
                    frame.data,
                );
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let wait_clip = |sink: &mut Sink| -> (PathBuf, u64) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let mut saved = None;
                let mut failed = None;
                sink.check(&mut |report| match report {
                    Report::ClipSaved { path, duration_ms } => saved = Some((path, duration_ms)),
                    Report::ClipFailed { error } => failed = Some(error),
                    _ => {}
                })
                .unwrap();
                if let Some(error) = failed {
                    panic!("unexpected clip failure: {error}");
                }
                if let Some(done) = saved {
                    return done;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for ClipSaved report");
        };

        // 1. Video-only own share clip (e.g. silent desktop / no audio capture).
        controls
            .send(Control::SaveClip {
                path: dir.path().join("own-silent"),
            })
            .unwrap();
        let (silent_path, silent_ms) = wait_clip(&mut sink);
        assert_eq!(
            silent_path.extension().and_then(|e| e.to_str()),
            Some("mp4")
        );
        assert!(silent_ms > 0);
        let silent_bytes = std::fs::read(&silent_path).unwrap();
        let mut decoded = Video::open(std::io::Cursor::new(silent_bytes), true).unwrap();
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.sound, None);
        let mut pictures = 0usize;
        while let Ok(next) = decoded.decode() {
            match next {
                Next::Picture(_) => pictures += 1,
                Next::Sound(_) => {}
                Next::End => break,
            }
        }
        assert!(
            pictures >= 3,
            "decoded {pictures} frames from video-only own clip"
        );

        // 2. Own share clip with outgoing Opus audio via `outgoing_audio_tap`.
        let tap = sink.replay.outgoing_audio_tap();
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.1f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        for i in 0..8u32 {
            let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
            tap(&pkt_buf[..n], i * 960);
        }
        controls
            .send(Control::SaveClip {
                path: dir.path().join("own-av"),
            })
            .unwrap();
        let (av_path, _) = wait_clip(&mut sink);
        let av_bytes = std::fs::read(&av_path).unwrap();
        let mut decoded_av = Video::open(std::io::Cursor::new(av_bytes), true).unwrap();
        assert_eq!((decoded_av.width, decoded_av.height), (width, height));
        assert_eq!(decoded_av.sound, Some((48_000, 2)));
        let (mut av_pics, mut av_snds) = (0usize, 0usize);
        while let Ok(next) = decoded_av.decode() {
            match next {
                Next::Picture(_) => av_pics += 1,
                Next::Sound(_) => {
                    if !decoded_av.sound().samples.is_empty() {
                        av_snds += 1;
                    }
                }
                Next::End => break,
            }
        }
        assert!(
            av_pics >= 3,
            "decoded {av_pics} video frames from own AV clip"
        );
        assert!(
            av_snds >= 1,
            "decoded {av_snds} Opus packets from own AV clip"
        );
    }

    #[test]
    fn replay_recorder_disabled_allocates_zero_and_toggling_off_clears_buffers() {
        let frames = Frames::create(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let (controls, received) = channel::channel();
        let mut sink = Sink {
            filter: effects::Filter::default(),
            writer: Writer::open(&frames.path().unwrap()).unwrap(),
            controls: received,
            server: None,
            sound: false,
            include_audio_pid: None,
            video: None,
            fps: 30,
            effort: Effort::Light,
            hardware: false,
            preview_bounds: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            started: Instant::now(),
            streaming: true,
            hide_preview: true,
            preview_due: None,
            last_local_preview: None,
            thumbnail: None,
            lost: None,
            rgba_scratch: Vec::new(),
            thumbnail_rx: None,
            replay: ReplayRecorder::new(false),
        };
        let tap = sink.replay.outgoing_audio_tap();
        let now = Instant::now();
        let sample_video = [0u8, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e];
        let sample_audio = [0xf8u8, 0xff, 0xfe, 0x01];

        // 1. Disabled by default: pushing video + audio stores zero packets,
        // spawns no spool thread, opens no temp files, and allocates zero capacity.
        sink.replay
            .push_video(Codec::H264, 160, 96, true, now, 0, &sample_video);
        tap(&sample_audio, 960);
        assert!(sink.replay.spool.is_none());
        assert_eq!(sink.replay.inspect_spool(), (0, 0, 0));
        {
            let audio = sink.replay.audio.inner.lock().unwrap();
            assert!(audio.meta.is_empty());
            assert_eq!(audio.meta.capacity(), 0);
            assert!(audio.bytes.is_empty());
            assert_eq!(audio.bytes.capacity(), 0);
        }
        let mut reports = Vec::new();
        sink.replay.save_clip(
            160,
            96,
            std::env::temp_dir().join("disabled-clip"),
            &mut |r| reports.push(r),
        );
        assert!(matches!(reports.as_slice(), [Report::ClipFailed { .. }]));

        // 2. Enabling live via Control::ReplayEnabled(true) resumes video + audio capture immediately.
        let serialized = serde_json::to_string(&Control::ReplayEnabled(true)).unwrap();
        let parsed: Control = serde_json::from_str(&serialized).unwrap();
        controls.send(parsed).unwrap();
        sink.check(&mut |_| {}).unwrap();
        sink.replay
            .push_video(Codec::H264, 160, 96, true, now, 3000, &sample_video);
        tap(&sample_audio, 1920);
        assert!(sink.replay.spool.is_some());
        assert_eq!(sink.replay.inspect_spool(), (1, sample_video.len(), 1));
        assert_eq!(sink.replay.audio.inner.lock().unwrap().meta.len(), 1);

        // 3. Disabling live via Control::ReplayEnabled(false) stops the spool thread,
        // deletes temp segments, and shrinks audio buffers to 0 capacity.
        controls.send(Control::ReplayEnabled(false)).unwrap();
        sink.check(&mut |_| {}).unwrap();
        assert!(sink.replay.spool.is_none());
        assert_eq!(sink.replay.inspect_spool(), (0, 0, 0));
        {
            let audio = sink.replay.audio.inner.lock().unwrap();
            assert!(audio.meta.is_empty());
            assert_eq!(audio.meta.capacity(), 0);
            assert!(audio.bytes.is_empty());
            assert_eq!(audio.bytes.capacity(), 0);
        }
    }

    #[test]
    fn replay_buffer_rotates_reclaims_segments_and_supports_consecutive_saves() {
        // Tiny 200 B soft / 400 B hard segment limits force rotation across GOPs.
        let mut buf = ReplayBuffer::with_limits(500, 200, 400);
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();

        // GOP 0 (220 B) -> segment 1
        buf.push_video(Codec::Vp8, true, t0, 0, &[0x10; 150]);
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_secs(1),
            90_000,
            &[0x11; 70],
        );
        // GOP 1 (220 B) -> triggers soft rotation onto segment 2
        buf.push_video(
            Codec::Vp8,
            true,
            t0 + Duration::from_secs(2),
            180_000,
            &[0x20; 150],
        );
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_secs(3),
            270_000,
            &[0x21; 70],
        );
        assert!(buf.segment_count() >= 2);

        // Two consecutive saves in the same GOP must both succeed and keep the sealed segment intact.
        let snap1 = buf.snapshot(640, 360, &audio).expect("first save");
        let snap2 = buf.snapshot(640, 360, &audio).expect("second save");
        assert_eq!(snap1.video.len(), 4);
        assert_eq!(snap2.video.len(), 4);
        assert_eq!(snap1.video[0].data[0], 0x10);
        assert_eq!(snap2.video[2].data[0], 0x20);

        // GOP 2 (220 B) exceeds 500 B cap -> evicts GOP 0 and reclaims segment 1.
        buf.push_video(
            Codec::Vp8,
            true,
            t0 + Duration::from_secs(4),
            360_000,
            &[0x30; 150],
        );
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_secs(5),
            450_000,
            &[0x31; 70],
        );
        assert!(buf.bytes <= 500);
        assert!(
            !buf.sealed.contains_key(&1),
            "evicted GOP's sealed segment handle must be released immediately"
        );
        let snap3 = buf.snapshot(640, 360, &audio).expect("post-eviction save");
        assert_eq!(snap3.video.len(), 4);
        assert_eq!(snap3.video[0].data[0], 0x20);
        assert_eq!(snap3.video[2].data[0], 0x30);
    }

    #[test]
    fn replay_recorder_discontinuity_latch_skips_orphaned_p_frames_until_keyframe() {
        let mut recorder = ReplayRecorder::new(true);
        let t0 = Instant::now();
        recorder.push_video_owned(Codec::Vp8, 320, 180, true, t0, 0, vec![0xA0; 32]);
        assert_eq!(recorder.inspect_spool(), (1, 32, 1));

        // (a) Simulate a non-blocking `Push` `try_send(Full)` drop: trailing P-frames
        // are skipped until the next clean keyframe, preserving prior valid GOPs.
        recorder.dropped_since_keyframe = true;
        recorder.push_video_owned(
            Codec::Vp8,
            320,
            180,
            false,
            t0 + Duration::from_millis(33),
            3_000,
            vec![0xA1; 32],
        );
        assert_eq!(
            recorder.inspect_spool(),
            (1, 32, 1),
            "orphaned P-frame after Push drop must be ignored"
        );

        recorder.push_video_owned(
            Codec::Vp8,
            320,
            180,
            true,
            t0 + Duration::from_millis(66),
            6_000,
            vec![0xB0; 48],
        );
        assert!(!recorder.dropped_since_keyframe);
        assert!(!recorder.pending_reset);
        assert_eq!(
            recorder.inspect_spool(),
            (2, 80, 1),
            "recovery keyframe after Push drop must preserve earlier valid GOPs"
        );

        // (b) Simulate a deferred `reset_video()` (`pending_reset` latched): non-keyframes
        // are skipped, and the next keyframe resets the buffer before appending.
        recorder.dropped_since_keyframe = true;
        recorder.pending_reset = true;
        recorder.push_video_owned(
            Codec::Vp8,
            320,
            180,
            false,
            t0 + Duration::from_millis(100),
            9_000,
            vec![0xB1; 24],
        );
        assert_eq!(
            recorder.inspect_spool(),
            (2, 80, 1),
            "non-keyframe must not sneak in before deferred reset"
        );

        recorder.push_video_owned(
            Codec::Vp8,
            320,
            180,
            true,
            t0 + Duration::from_millis(133),
            12_000,
            vec![0xC0; 40],
        );
        assert!(!recorder.dropped_since_keyframe);
        assert!(!recorder.pending_reset);
        assert_eq!(
            recorder.inspect_spool(),
            (1, 40, 1),
            "pending_reset must clear prior GOPs cleanly before appending the new keyframe"
        );
    }

    #[test]
    fn replay_recorder_watch_owned_path_remuxes_with_incoming_audio() {
        use crate::video::{Next, Video};
        use yapfast_discord::opus;

        let mut recorder = ReplayRecorder::new(true);
        let audio_tap = recorder.incoming_audio_tap();
        let (width, height) = (160u32, 96u32);
        let mut enc = Encoder::new(Codec::H264, width, height, 30, 400, Effort::Fastest, false)
            .expect("x264 encoder");
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let t0 = Instant::now();
        for i in 0..6u64 {
            for px in rgba.chunks_exact_mut(4) {
                px[0] = (40 + i as u8 * 25).min(240);
                px[1] = 120;
                px[2] = 60;
                px[3] = 255;
            }
            if let Some(frame) = enc.encode(&rgba, i * 3_000, i == 0).unwrap() {
                recorder.push_video_owned(
                    Codec::H264,
                    0,
                    0,
                    frame.keyframe,
                    t0 + Duration::from_millis(i * 33),
                    (i * 3_000) as u32,
                    frame.data.to_vec(),
                );
            }
        }
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.15f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        for i in 0..8u16 {
            let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
            audio_tap(&ReceivedSound {
                ssrc: 77,
                sequence: i,
                timestamp: u32::from(i) * 960,
                data: pkt_buf[..n].to_vec(),
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let mut saved = None;
        let mut failed = None;
        recorder.save_clip(width, height, dir.path().join("watch-av"), &mut |r| {
            if let Report::ClipFailed { error } = r {
                failed = Some(error);
            }
        });
        assert!(failed.is_none(), "unexpected immediate failure: {failed:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            recorder.drain_reports(&mut |r| match r {
                Report::ClipSaved { path, duration_ms } => saved = Some((path, duration_ms)),
                Report::ClipFailed { error } => failed = Some(error),
                _ => {}
            });
            if failed.is_some() || saved.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(failed.is_none(), "unexpected clip failure: {failed:?}");
        let (path, duration_ms) = saved.expect("watch clip saved");
        assert!(duration_ms > 0);
        let bytes = std::fs::read(&path).unwrap();
        let mut decoded = Video::open(std::io::Cursor::new(bytes), true).unwrap();
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.sound, Some((48_000, 2)));
        let (mut pics, mut snds) = (0usize, 0usize);
        while let Ok(next) = decoded.decode() {
            match next {
                Next::Picture(_) => pics += 1,
                Next::Sound(_) if !decoded.sound().samples.is_empty() => snds += 1,
                Next::Sound(_) => {}
                Next::End => break,
            }
        }
        assert!(pics >= 3, "decoded {pics} frames");
        assert!(snds >= 1, "decoded {snds} audio frames");
    }

    #[test]
    fn replay_buffer_single_oversized_gop_clears_orphans_and_recovers_on_next_keyframe() {
        let mut buf = ReplayBuffer::with_max_bytes(200);
        let audio = ReplayAudioBuffer::default();
        let t0 = Instant::now();

        // Single GOP that grows past the 200B cap without any second keyframe.
        buf.push_video(Codec::Vp8, true, t0, 0, &[0xA0; 100]);
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(33),
            3_000,
            &[0xA1; 80],
        );
        assert!(buf.has_keyframe());
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(66),
            6_000,
            &[0xA2; 80],
        );
        // Must clear undecodable orphan P-frames instead of retaining a keyless buffer.
        assert!(buf.frames.is_empty());
        assert_eq!(buf.bytes, 0);
        assert!(!buf.has_keyframe());

        // Subsequent orphan P-frames stay ignored until a clean keyframe arrives.
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(100),
            9_000,
            &[0xA3; 50],
        );
        assert!(buf.frames.is_empty());

        // Next keyframe restores clip snapshots immediately.
        buf.push_video(
            Codec::Vp8,
            true,
            t0 + Duration::from_millis(133),
            12_000,
            &[0xB0; 90],
        );
        buf.push_video(
            Codec::Vp8,
            false,
            t0 + Duration::from_millis(166),
            15_000,
            &[0xB1; 40],
        );
        assert!(buf.has_keyframe());
        let snap = buf.snapshot(640, 360, &audio).expect("recovered snapshot");
        assert_eq!(snap.video.len(), 2);
        assert!(snap.video[0].keyframe);
        assert_eq!(snap.video[0].data[0], 0xB0);
    }

    #[test]
    fn replay_recorder_requests_initial_periodic_and_escalated_keyframes() {
        let mut recorder = ReplayRecorder::new(false);
        let t0 = Instant::now();
        assert_eq!(
            recorder.poll_keyframe_action(t0),
            ReplayKeyframeAction::None
        );

        // Enabling mid-stream requests an initial soft keyframe immediately.
        recorder.set_enabled(true);
        assert_eq!(
            recorder.poll_keyframe_action(t0),
            ReplayKeyframeAction::SoftPli
        );
        // Rate-limited within retry window.
        assert_eq!(
            recorder.poll_keyframe_action(t0 + Duration::from_secs(1)),
            ReplayKeyframeAction::None
        );
        // Second retry still soft PLI, third escalates to non-gating FIR nudge.
        assert_eq!(
            recorder.poll_keyframe_action(t0 + REPLAY_KEYFRAME_RETRY),
            ReplayKeyframeAction::SoftPli
        );
        assert_eq!(
            recorder.poll_keyframe_action(t0 + REPLAY_KEYFRAME_RETRY * 2),
            ReplayKeyframeAction::FirNudge
        );

        // Once a keyframe is confirmed written by the spool, requests stop while screen is static.
        let t_kf = t0 + REPLAY_KEYFRAME_RETRY * 2 + Duration::from_millis(200);
        recorder.push_video(Codec::Vp8, 320, 180, true, t_kf, 0, &[0x10; 40]);
        assert!(!recorder.has_keyframe() || recorder.inspect_spool().0 >= 1);
        assert_eq!(recorder.inspect_spool().0, 1);
        assert!(recorder.has_keyframe());
        assert_eq!(
            recorder.poll_keyframe_action(t_kf + REPLAY_KEYFRAME_INTERVAL + Duration::from_secs(5)),
            ReplayKeyframeAction::None,
            "static stream with no delta frames must not send periodic PLIs"
        );

        // Active stream receiving delta frames triggers periodic refresh at REPLAY_KEYFRAME_INTERVAL.
        recorder.push_video(
            Codec::Vp8,
            320,
            180,
            false,
            t_kf + Duration::from_secs(1),
            90_000,
            &[0x11; 20],
        );
        assert_eq!(
            recorder.poll_keyframe_action(t_kf + REPLAY_KEYFRAME_INTERVAL - Duration::from_secs(1)),
            ReplayKeyframeAction::None
        );
        assert_eq!(
            recorder.poll_keyframe_action(t_kf + REPLAY_KEYFRAME_INTERVAL),
            ReplayKeyframeAction::SoftPli
        );
    }

    #[test]
    fn hidden_stream_skips_shm_writes_and_republishes_latest_static_picture_b_on_resume() {
        let frames = Frames::create_i420(64, 64).unwrap();
        let path = frames.path().unwrap();
        let mut writer = Writer::open(&path).unwrap();
        frames.unlink();

        let mk_buf = |luma: u8| {
            let y = vec![luma; 64 * 64];
            let uv = vec![128u8; 32 * 32];
            (y, uv)
        };
        let (ya, uva) = mk_buf(40);
        let pic_a = crate::picture::I420 {
            width: 64,
            height: 64,
            y: &ya,
            u: &uva,
            v: &uva,
            strides: [64, 32, 32],
            color: crate::picture::ColorInfo::default(),
        };
        let (yb, uvb) = mk_buf(210);
        let pic_b = crate::picture::I420 {
            width: 64,
            height: 64,
            y: &yb,
            u: &uvb,
            v: &uvb,
            strides: [64, 32, 32],
            color: crate::picture::ColorInfo::default(),
        };

        let now = Instant::now();
        let mut state = WatchState {
            max_width: 64,
            max_height: 64,
            decoder_has_picture: true,
            decoder_needs_h264_params: false,
            decoder_needs_hevc_params: false,
            decoder_needs_av1_params: false,
            consecutive_failures: 0,
            frames_fed_since_picture: 0,
            recovered_count: 0,
            recovered_escalator: RecoveredEscalator::default(),
            soft_pli_count: 0,
            fir_nudge_count: 0,
            hard_pli_count: 0,
            failures: 0,
            corrupt_count: 0,
            flush_count: 0,
            shown: true,
            reconnecting_reported: false,
            awaiting_post_reconnect_picture: false,
            started: now,
            last_picture: now,
            max_picture_gap: Duration::ZERO,
            last_picture_at: Some(now),
            last_decoded_at: Some(now),
            pacer: PlayoutPacer::new(),
            last_taken_frames: 0,
            last_taken_at: now,
            decoded_total: 1,
            published: 1,
            publish_errors: 0,
            stats_at: now - Duration::from_secs(2),
            stats_decoded: 0,
            stats_frames: 0,
            stats_bytes: 0,
            stats_taken_base: 0,
            last_width: 64,
            last_height: 64,
            last_codec: Some(Codec::H264),
            hidden_since: None,
            hidden_frame: None,
            retry_hidden: None,
            scratch: Vec::new(),
        };

        // 1. Visible stream shows picture A.
        state.write_i420_to_shared(pic_a, &mut writer).unwrap();
        assert_eq!(frames.take_stream(|_, _, p, _| p[0]), Some(40));
        state.stats_taken_base = writer.taken_frames();

        // 2. Stream becomes hidden past grace, source changes to static picture B.
        frames.set_watch_visible(false);
        assert!(!writer.watch_visible());
        state.hidden_since = Some(Instant::now() - WATCH_HIDE_GRACE - Duration::from_millis(50));
        let mut enc = Encoder::new(Codec::H264, 64, 64, 30, 300, Effort::Fastest, false).unwrap();
        let packet = enc.encode_picture(&pic_b, 0, true).unwrap().unwrap();
        let mut dec = Decoder::with_threads(Codec::H264, 1).unwrap();
        let b = dec.decode(packet.data).unwrap().unwrap();
        assert!(state.cache_hidden(&writer, &b, Instant::now()));
        assert!(state.hidden_frame.as_ref().unwrap().direct.is_some());
        assert!(dec.receive().unwrap().is_none());
        drop(dec);
        state.last_decoded_at = Some(now);
        // Zero new shared-memory writes while hidden!
        assert!(!frames.has_fresh());

        // 3. Honest stats while hidden report StreamPhase::Hidden and consumed_fps == 0.
        let mut reports = Vec::new();
        state.maybe_report_stats(
            Instant::now(),
            &writer,
            &Link::Connected,
            false,
            false,
            5,
            0,
            0,
            &mut |r| reports.push(r),
        );
        let Report::Watching(stats) = reports.pop().expect("watch stats emitted") else {
            panic!("expected WatchStats");
        };
        assert_eq!(stats.phase, crate::voice::StreamPhase::Hidden);
        assert_eq!(stats.consumed_fps, 0);

        // 4. Stream becomes visible again with NO new RTP packet (source static at B):
        // republish_hidden_if_requested immediately publishes B and frees hidden_frame.
        frames.set_watch_visible(true);
        assert!(
            frames.current_stream(|_, _, _, _| ()).is_none(),
            "old front before republish"
        );
        assert!(!writer.defer_watch_picture(), "visible again");
        let mut resume_reports = Vec::new();
        assert!(
            state.republish_hidden_if_requested(&mut writer, &mut |r| { resume_reports.push(r) })
        );
        assert!(state.hidden_frame.is_none());
        assert_eq!(
            frames.take_stream(|w, h, p, _| (w, h, p[0])),
            Some((64, 64, 210)),
            "resuming a hidden static stream must show latest picture B immediately"
        );

        assert_eq!(state.last_picture_at, Some(now));
        frames.set_watch_visible(false);
        let mut dec = Decoder::with_threads(Codec::H264, 1).unwrap();
        let b = dec.decode(packet.data).unwrap().unwrap();
        assert!(!state.cache_hidden(&writer, &b, now));
        assert!(state.cache_hidden(&writer, &b, now + WATCH_HIDE_GRACE));
        state.begin_reconnect();
        frames.set_watch_visible(true);
        assert!(
            !state.republish_hidden_if_requested(&mut writer, &mut |_| panic!("stale picture"))
        );
        assert!(state.awaiting_post_reconnect_picture);
        assert!(!frames.has_fresh());

        // 5. Stalled UI consumer: published frames > 0 but taken == 0 -> fps decays honestly to 0.
        state.stats_at = Instant::now() - Duration::from_secs(2);
        state.stats_frames = 30;
        state.stats_decoded = 30;
        state.stats_taken_base = writer.taken_frames();
        let mut stall_reports = Vec::new();
        state.maybe_report_stats(
            Instant::now(),
            &writer,
            &Link::Connected,
            false,
            false,
            35,
            2,
            1,
            &mut |r| stall_reports.push(r),
        );
        let Report::Watching(stalled) = stall_reports.pop().expect("stalled watch stats") else {
            panic!("expected WatchStats");
        };
        assert!(stalled.published_fps > 0);
        assert_eq!(stalled.consumed_fps, 0);
        assert_eq!(
            stalled.fps, 0,
            "honest FPS must not mask a stalled UI consumer with published_fps"
        );
        assert_eq!(stalled.packets_lost, 2);
    }

    #[cfg(windows)]
    #[test]
    fn worker_drop_is_non_blocking_and_reaps_unresponsive_processes_without_orphans() {
        let spawn_dummy = |cmd: &str| -> Worker {
            let mut child = Command::new("cmd")
                .args(["/C", cmd])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn cmd dummy");
            let pid = child.id();
            let job = ProcessJob::attach(&child);
            let slot = WorkerSlot::acquire().unwrap();
            let stdin = Some(
                control_writer(
                    child.stdin.take().unwrap(),
                    "x".repeat(1024 * 1024),
                    slot.clone(),
                )
                .unwrap(),
            );
            register_worker_pid(pid, "test");
            Worker {
                child: Arc::new(Mutex::new(child)),
                pid,
                stdin,
                slot,
                job,
            }
        };

        // 1. Multiple unresponsive workers dropped simultaneously must NOT block the caller.
        let mut pids = Vec::new();
        let workers: Vec<Worker> = (0..3)
            .map(|_| {
                let w = spawn_dummy("ping -n 30 127.0.0.1 >nul");
                pids.push(w.pid());
                w
            })
            .collect();
        // Hold the remaining admission permits while the pipe writers block.
        let mut held = vec![];
        while let Ok(slot) = WorkerSlot::acquire() {
            held.push(slot);
        }
        assert!(WorkerSlot::acquire().is_err());
        drop(held);
        let drop_started = Instant::now();
        drop(workers);
        eprintln!("worker drop us={}", drop_started.elapsed().as_micros());
        assert!(
            drop_started.elapsed() < Duration::from_millis(100),
            "Worker::drop must be non-blocking (took {:?})",
            drop_started.elapsed()
        );

        // 2. Fast normal exit worker + closed-stdin worker also reap cleanly.
        let mut fast = spawn_dummy("exit 0");
        fast.stdin = None;
        let fast_pid = fast.pid();
        drop(fast);

        // 3. Flush waits for background reaper to finish grace + force kill, leaving zero orphans.
        flush_worker_shutdowns(Duration::from_secs(3));
        eprintln!("cleanup ms={}", drop_started.elapsed().as_millis());
        assert_eq!(ADMITTED.load(Ordering::Acquire), 0);
        for pid in pids.into_iter().chain(std::iter::once(fast_pid)) {
            assert!(
                !active_worker_pids()
                    .iter()
                    .any(|&(active, _)| active == pid)
            );
            assert!(
                crate::process_stats::process_by_pid(pid).is_none(),
                "worker pid {pid} leaked as an orphan after flush_worker_shutdowns"
            );
        }
    }

    /// Compare both cache operations on *the same* decoded pictures. Timings exclude decode.
    #[test]
    #[ignore = "synthetic H264 cache comparison; run with --profile measure"]
    fn measure_hidden_cache_versus_copy() {
        let mut cache = HiddenI420::default();
        let mut legacy = HiddenI420::default();
        for (w, h) in [(3840u32, 2160u32), (1280, 720), (3840, 2160)] {
            let packets = [48u8, 192].map(|level| {
                let mut enc =
                    Encoder::new(Codec::H264, w, h, 30, 8000, Effort::Fastest, false).unwrap();
                let y = vec![level; (w * h) as usize];
                let uv = vec![128; y.len() / 4];
                let input = crate::picture::I420 {
                    width: w,
                    height: h,
                    y: &y,
                    u: &uv,
                    v: &uv,
                    strides: [w, w / 2, w / 2],
                    color: crate::picture::ColorInfo::default(),
                };
                enc.encode_picture(&input, 0, true)
                    .unwrap()
                    .unwrap()
                    .data
                    .to_vec()
            });
            let mut dec = Decoder::with_threads(Codec::H264, 2).unwrap();
            let mut copy = Duration::ZERO;
            let mut keep = Duration::ZERO;
            let mut copied = 0;
            for n in 0..62 {
                let pic = dec.decode(&packets[n % 2]).unwrap().unwrap();
                let mut measure_copy = || {
                    let start = Instant::now();
                    legacy.copy_from(pic.i420());
                    std::hint::black_box(&legacy);
                    if n >= 2 {
                        copy += start.elapsed();
                        copied += legacy.y.len() + legacy.u.len() + legacy.v.len();
                    }
                };
                let mut measure_keep = || {
                    let start = Instant::now();
                    cache.keep(&pic, start);
                    std::hint::black_box(&cache);
                    if n >= 2 {
                        keep += start.elapsed();
                    }
                };
                if n % 2 == 0 {
                    measure_copy();
                    measure_keep();
                } else {
                    measure_keep();
                    measure_copy();
                }
                assert!(cache.direct.is_some());
                assert!(std::ptr::eq(
                    cache.as_i420().y.as_ptr(),
                    pic.i420().y.as_ptr()
                ));
                assert_eq!(cache.as_i420().y[0], legacy.y[0]);
                assert_eq!(cache.as_i420().y[0] > 110, n % 2 == 1);
            }
            drop(dec);
            assert!(cache.as_i420().y[0] > 110);
            let cap = cache.y.capacity() + cache.u.capacity() + cache.v.capacity();
            assert_eq!(cap, 0);
            eprintln!(
                "CACHE width={w} n=60 copy_us={} keep_us={} legacy_written={copied} heap_yuv_capacity={cap}",
                copy.as_micros(),
                keep.as_micros()
            );
        }
    }

    #[test]
    fn probe_real_720_and_1080_switch_rejects_incomplete_idr() {
        for (w, h) in [(1280u32, 720u32), (1920, 1080)] {
            let mut enc =
                Encoder::new(Codec::H264, w, h, 30, 8000, Effort::Fastest, false).unwrap();
            let mut decoder = Decoder::with_threads(Codec::H264, 1).unwrap();
            let uv = vec![128u8; (w * h / 4) as usize];
            for (i, value) in [36u8, 198, 64].into_iter().enumerate() {
                let y = vec![value; (w * h) as usize];
                let pic = crate::picture::I420 {
                    width: w,
                    height: h,
                    y: &y,
                    u: &uv,
                    v: &uv,
                    strides: [w, w / 2, w / 2],
                    color: crate::picture::ColorInfo::default(),
                };
                let packet = enc
                    .encode_picture(&pic, i as u64 * 3000, i == 0)
                    .unwrap()
                    .unwrap();
                if i == 0 {
                    assert!(validates_layer(Codec::H264, packet.data));
                    assert!(!validates_layer(
                        Codec::H264,
                        &packet.data[..packet.data.len() / 2]
                    ));
                }
                let result = decoder.decode(packet.data).unwrap().unwrap();
                assert_eq!((result.width, result.height), (w, h));
                assert!(result.i420().y[0].abs_diff(value) < 4);
            }
        }
    }

    #[test]
    fn write_replay_clip_bytes_handles_collisions_faults_unicode_and_suffix_exhaustion() {
        let root = tempfile::tempdir().unwrap();
        let unicode_dir = root.path().join("Клипы Тест 🎬");
        let base = unicode_dir.join("clip-20261222-120000");

        // Pre-existing target file and stale temp file stay untouched.
        std::fs::create_dir_all(&unicode_dir).unwrap();
        let existing = base.with_extension("mp4");
        std::fs::write(&existing, b"EXISTING").unwrap();
        let stale_tmp = unicode_dir.join(".yapfast-clip-999999-1.tmp");
        std::fs::write(&stale_tmp, b"STALE").unwrap();

        // Concurrent same-second saves never overwrite existing or each other.
        let (p1, p2) = std::thread::scope(|scope| {
            let b1 = base.clone();
            let b2 = base.clone();
            let h1 = scope.spawn(move || {
                write_replay_clip_bytes(b"CLIP-A", "mp4", 1500, &b1, None, 999).unwrap()
            });
            let h2 = scope.spawn(move || {
                write_replay_clip_bytes(b"CLIP-B", "mp4", 2500, &b2, None, 999).unwrap()
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_ne!(p1.0, existing);
        assert_ne!(p2.0, existing);
        assert_ne!(p1.0, p2.0);
        assert_eq!(std::fs::read(&existing).unwrap(), b"EXISTING");
        let contents = [std::fs::read(&p1.0).unwrap(), std::fs::read(&p2.0).unwrap()];
        assert!(contents.contains(&b"CLIP-A".to_vec()));
        assert!(contents.contains(&b"CLIP-B".to_vec()));
        // Only the pre-existing stale temp file remains; new .tmp files cleaned up.
        let temps: Vec<_> = std::fs::read_dir(&unicode_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert_eq!(temps.len(), 1);
        assert_eq!(temps[0].path(), stale_tmp);

        // Suffix exhaustion returns an error and leaves all files intact.
        let exhaust_base = unicode_dir.join("exhaust");
        let e1 = write_replay_clip_bytes(b"ONE", "mp4", 1000, &exhaust_base, None, 2).unwrap();
        let e2 = write_replay_clip_bytes(b"TWO", "mp4", 1000, &exhaust_base, None, 2).unwrap();
        let err = write_replay_clip_bytes(b"THREE", "mp4", 1000, &exhaust_base, None, 2)
            .expect_err("must refuse to overwrite on suffix exhaustion");
        assert!(err.to_string().to_lowercase().contains("too many clips"));
        assert_eq!(std::fs::read(&e1.0).unwrap(), b"ONE");
        assert_eq!(std::fs::read(&e2.0).unwrap(), b"TWO");

        // Injected StorageFull and PermissionDenied faults leave zero files and allow retry.
        let fault_base = unicode_dir.join("fault");
        assert!(
            write_replay_clip_bytes(
                b"FULL",
                "mp4",
                1000,
                &fault_base,
                Some(std::io::ErrorKind::StorageFull),
                999,
            )
            .is_err()
        );
        assert!(
            write_replay_clip_bytes(
                b"DENIED",
                "mp4",
                1000,
                &fault_base,
                Some(std::io::ErrorKind::PermissionDenied),
                999,
            )
            .is_err()
        );
        assert!(!fault_base.with_extension("mp4").exists());
        let recovered =
            write_replay_clip_bytes(b"OK", "mp4", 1200, &fault_base, None, 999).unwrap();
        assert_eq!(std::fs::read(&recovered.0).unwrap(), b"OK");

        // Unavailable / invalid directory path returns clean error.
        let missing = root.path().join("missing\0invalid").join("clip");
        assert!(write_replay_clip_bytes(b"NO", "mp4", 500, &missing, None, 999).is_err());
    }

    #[test]
    fn replay_buffer_mid_stream_params_trims_30s_and_bridges_ssrc_switch() {
        let mut buf = ReplayBuffer::default();
        let audio = ReplayAudioBuffer::default();
        audio.set_enabled(true);
        let t0 = Instant::now();

        // Feed HEVC VPS/SPS/PPS via parameter update (as when cached prior to enabling replay),
        // then push IDR without inline params.
        let param_frame = [
            0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73, // PPS (34)
        ];
        buf.update_params(Codec::H265, &param_frame);
        let idr_only = [0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01, 0x02];
        buf.push_video(Codec::H265, true, t0, 0, &idr_only);
        let extra = buf.extra_params(Codec::H265);
        assert!(extra.windows(4).any(|w| w == [0x40, 0x01, 0x0C, 0x01]));
        assert!(extra.windows(4).any(|w| w == [0x42, 0x01, 0x01, 0x01]));
        assert!(extra.windows(4).any(|w| w == [0x44, 0x01, 0xC1, 0x73]));

        // 35s of GOPs trims oldest GOPs while preserving >=30s window.
        for sec in 1..=35u64 {
            buf.push_video(
                Codec::H265,
                true,
                t0 + Duration::from_secs(sec),
                (sec * 90_000) as u32,
                &idr_only,
            );
        }
        assert!(buf.frames.len() <= 32, "frames={}", buf.frames.len());
        let span = buf
            .frames
            .back()
            .unwrap()
            .received_at
            .saturating_duration_since(buf.frames.front().unwrap().received_at);
        assert!(span >= REPLAY_WINDOW, "span={span:?}");

        // Non-overlapping SSRC switch retains packets from BOTH SSRCs with monotonic timestamps.
        let a_start = t0 + Duration::from_secs(20);
        audio.push_at(a_start, 1001, 0, &[0xFC, 0xFF, 0xFE]);
        audio.push_at(
            a_start + Duration::from_millis(20),
            1001,
            960,
            &[0xFC, 0xFF, 0xFE],
        );
        audio.push_at(
            a_start + Duration::from_millis(400),
            2002,
            50_000,
            &[0xFC, 0xFF, 0xFE],
        );
        audio.push_at(
            a_start + Duration::from_millis(420),
            2002,
            50_960,
            &[0xFC, 0xFF, 0xFE],
        );
        let snap = buf.snapshot(320, 180, &audio).expect("snapshot");
        assert!(
            snap.audio.len() == 4,
            "got {} audio packets across SSRC switch",
            snap.audio.len()
        );
        for pair in snap.audio.windows(2) {
            assert!(
                pair[1].pts_ms > pair[0].pts_ms,
                "non-monotonic audio pts: {pair:?}"
            );
        }
    }

    #[test]
    fn worker_network_config_ipc_parity_and_secret_redaction() {
        struct ResetNet;
        impl Drop for ResetNet {
            fn drop(&mut self) {
                yapfast_discord::net::set_proxy(None);
                yapfast_discord::net::set_prime(None);
                yapfast_discord::net::set_bypass_mode(
                    yapfast_discord::connectivity::BypassMode::AutoTurkey,
                );
                yapfast_discord::net::reset_connectivity_session();
            }
        }
        let _reset = ResetNet;

        // Snapshot effective parent settings into WorkerNetworkConfig.
        yapfast_discord::net::set_bypass_mode(yapfast_discord::connectivity::BypassMode::Off);
        yapfast_discord::net::set_proxy(Some(
            yapfast_discord::net::Proxy::parse("socks5h://bob:TopSecretPass99@127.0.0.1:1080")
                .unwrap(),
        ));
        yapfast_discord::net::set_prime(Some(
            yapfast_discord::net::Prime::from_inputs("aa bb", "00, 01", 75).unwrap(),
        ));

        let cfg = yapfast_discord::net::worker_config();
        assert_eq!(
            cfg.bypass_mode,
            yapfast_discord::connectivity::BypassMode::Off
        );
        assert!(cfg.proxy_url.is_some());
        assert!(cfg.prime.is_some());

        // Debug representation MUST redact credentials so logs never leak proxy passwords.
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("TopSecretPass99"), "{dbg}");
        assert!(dbg.contains("***@127.0.0.1:1080"), "{dbg}");

        // Round-trip over JSON IPC line (Job::Share & Control::Network) into a clean worker state.
        let json = serde_json::to_string(&Control::Network(cfg.clone())).unwrap();
        let decoded: Control = serde_json::from_str(&json).unwrap();
        let Control::Network(decoded_cfg) = decoded else {
            panic!("expected Control::Network");
        };

        yapfast_discord::net::set_bypass_mode(
            yapfast_discord::connectivity::BypassMode::AutoTurkey,
        );
        yapfast_discord::net::set_proxy(None);
        yapfast_discord::net::set_prime(None);

        yapfast_discord::net::apply_worker_config(decoded_cfg);
        assert_eq!(
            yapfast_discord::net::bypass_mode(),
            yapfast_discord::connectivity::BypassMode::Off
        );
        assert_eq!(
            yapfast_discord::net::proxy().unwrap().redacted(),
            "socks5h://***@127.0.0.1:1080"
        );
        let applied_prime = yapfast_discord::net::prime_setting().unwrap();
        assert_eq!(
            applied_prime.packets,
            vec![vec![0xaa, 0xbb], vec![0], vec![1]]
        );
        assert_eq!(applied_prime.delay, Duration::from_millis(75));

        // Child status update merges into parent diagnostics cleanly without secrets.
        yapfast_discord::net::reset_connectivity_session();
        yapfast_discord::connectivity::merge_worker_update(
            yapfast_discord::connectivity::WorkerConnectivityUpdate::VoiceStage(
                yapfast_discord::connectivity::StageStatus::BypassUsed(
                    yapfast_discord::connectivity::BypassKind::AutoUdpPrime,
                ),
            ),
        );
        yapfast_discord::connectivity::merge_worker_update(
            yapfast_discord::connectivity::WorkerConnectivityUpdate::MediaFlow {
                outbound: true,
                inbound: true,
            },
        );
        let snap = yapfast_discord::net::connectivity_snapshot();
        assert_eq!(
            snap.voice_stream,
            yapfast_discord::connectivity::StageStatus::BypassUsed(
                yapfast_discord::connectivity::BypassKind::AutoUdpPrime
            )
        );
        assert!(snap.voice_media_outbound);
        assert!(snap.voice_media_inbound);
    }

    /// Minimal RFC 3174 SHA-1 for RFC 6455 Sec-WebSocket-Accept in tests.
    fn test_sha1(input: &[u8]) -> [u8; 20] {
        let mut h: [u32; 5] = [
            0x6745_2301,
            0xefcd_ab89,
            0x98ba_dcfe,
            0x1032_5476,
            0xc3d2_e1f0,
        ];
        let bit_len = (input.len() as u64) * 8;
        let mut msg = input.to_vec();
        msg.push(0x80);
        while (msg.len() % 64) != 56 {
            msg.push(0);
        }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 80];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut b, mut c, mut d, mut e] = h;
            for (i, &wi) in w.iter().enumerate() {
                let (f, k) = match i {
                    0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999),
                    20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                    40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                    _ => (b ^ c ^ d, 0xca62_c1d6),
                };
                let temp = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(wi);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = temp;
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
        }
        let mut out = [0u8; 20];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    async fn test_ws_accept(stream: &mut tokio::net::TcpStream) -> bool {
        use base64::Engine;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut head = Vec::with_capacity(512);
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut b).await {
                Ok(1) => head.push(b[0]),
                _ => return false,
            }
            if head.len() > 8192 {
                return false;
            }
        }
        let text = String::from_utf8_lossy(&head);
        let Some(key) = text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("sec-websocket-key")
                .then(|| v.trim().to_owned())
        }) else {
            return false;
        };
        let accept = base64::engine::general_purpose::STANDARD.encode(test_sha1(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.is_ok() && stream.flush().await.is_ok()
    }

    async fn test_ws_send_text(stream: &mut tokio::net::TcpStream, payload: &str) -> bool {
        use tokio::io::AsyncWriteExt;
        let bytes = payload.as_bytes();
        let mut frame = Vec::with_capacity(bytes.len() + 10);
        frame.push(0x81); // FIN + text
        if bytes.len() < 126 {
            frame.push(bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(bytes);
        stream.write_all(&frame).await.is_ok() && stream.flush().await.is_ok()
    }

    async fn test_ws_recv_text(stream: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        loop {
            let mut hdr = [0u8; 2];
            stream.read_exact(&mut hdr).await.ok()?;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = u64::from(hdr[1] & 0x7f);
            if len == 126 {
                let mut ext = [0u8; 2];
                stream.read_exact(&mut ext).await.ok()?;
                len = u64::from(u16::from_be_bytes(ext));
            } else if len == 127 {
                let mut ext = [0u8; 8];
                stream.read_exact(&mut ext).await.ok()?;
                len = u64::from_be_bytes(ext);
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                stream.read_exact(&mut m).await.ok()?;
                Some(m)
            } else {
                None
            };
            let mut data = vec![0u8; len as usize];
            stream.read_exact(&mut data).await.ok()?;
            if let Some(m) = mask {
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte ^= m[i % 4];
                }
            }
            if opcode == 0x08 {
                return None;
            }
            if opcode == 0x01 {
                return String::from_utf8(data).ok();
            }
        }
    }

    #[test]
    fn share_worker_applies_ipc_network_config_and_streams_media_after_primed_udp_recovery() {
        use tokio::net::{TcpListener, UdpSocket};

        struct ResetNet;
        impl Drop for ResetNet {
            fn drop(&mut self) {
                yapfast_discord::net::set_proxy(None);
                yapfast_discord::net::set_prime(None);
                yapfast_discord::net::set_bypass_mode(
                    yapfast_discord::connectivity::BypassMode::AutoTurkey,
                );
                yapfast_discord::net::reset_connectivity_session();
            }
        }
        let _reset = ResetNet;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let media_packets_received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let media_bg = media_packets_received.clone();
        let primed_recovered = Arc::new(AtomicBool::new(false));
        let primed_bg = primed_recovered.clone();

        let (ws_port, _server_handle) = rt.block_on(async {
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let udp_port = udp.local_addr().unwrap().port();
            let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_port = ws_listener.local_addr().unwrap().port();

            let key: Vec<u8> = (0u8..32u8).collect();
            let key_for_ws = key.clone();

            let handle = tokio::spawn(async move {
                let udp_task = tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let mut seen: HashMap<u16, Vec<Vec<u8>>> = HashMap::new();
                    let mut accepted_port: Option<u16> = None;
                    while let Ok((len, from)) = udp.recv_from(&mut buf).await {
                        let pkt = buf[..len].to_vec();
                        if accepted_port == Some(from.port()) {
                            // Count actual outbound encrypted RTP media packets (>20 bytes) after discovery!
                            if len > 20 {
                                media_bg.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                        let list = seen.entry(from.port()).or_default();
                        list.push(pkt);
                        if len == 74
                            && list.len() >= 3
                            && list[0] == vec![0u8]
                            && list[1] == vec![1u8]
                        {
                            accepted_port = Some(from.port());
                            primed_bg.store(true, Ordering::Relaxed);
                            let mut reply = [0u8; 74];
                            reply[..2].copy_from_slice(&2u16.to_be_bytes());
                            reply[2..4].copy_from_slice(&70u16.to_be_bytes());
                            reply[8..17].copy_from_slice(b"127.0.0.1");
                            reply[72..74].copy_from_slice(&from.port().to_be_bytes());
                            let _ = udp.send_to(&reply, from).await;
                        }
                    }
                });

                if let Ok((mut stream, _)) = ws_listener.accept().await
                    && test_ws_accept(&mut stream).await
                {
                    let _ = test_ws_recv_text(&mut stream).await;
                    let _ = test_ws_send_text(
                        &mut stream,
                        r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
                    )
                    .await;
                    let _ = test_ws_send_text(
                        &mut stream,
                        &format!(
                            r#"{{"op":2,"d":{{"ssrc":100,"ip":"127.0.0.1","port":{udp_port},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":101,"rtx_ssrc":102}}]}}}}"#
                        ),
                    )
                    .await;
                    while let Some(t) = test_ws_recv_text(&mut stream).await {
                        if t.contains("\"op\":1") {
                            break;
                        }
                    }
                    let _ = test_ws_send_text(
                        &mut stream,
                        &serde_json::json!({
                            "op": 4,
                            "d": {
                                "mode": "aead_xchacha20_poly1305_rtpsize",
                                "secret_key": key_for_ws,
                                "video_codec": "H264",
                                "dave_protocol_version": 0
                            }
                        })
                        .to_string(),
                    )
                    .await;
                    tokio::time::sleep(Duration::from_secs(6)).await;
                }
                udp_task.abort();
            });
            (ws_port, handle)
        });

        let frames = Frames::create_i420(PREVIEW_WIDTH, PREVIEW_HEIGHT).unwrap();
        let job = Job::Share {
            effects: VideoFx::default(),
            source: Source::TestPattern,
            frames: frames.path().unwrap(),
            width: PREVIEW_WIDTH,
            height: PREVIEW_HEIGHT,
            fps: 15,
            effort: Effort::Light,
            hardware: false,
            include_audio_pid: None,
            enhanced_preview: false,
            hide_preview: true,
            replay_enabled: false,
            network: yapfast_discord::connectivity::WorkerNetworkConfig {
                bypass_mode: yapfast_discord::connectivity::BypassMode::AutoTurkey,
                proxy_url: None,
                prime: None,
            },
        };
        let (input, mut feed) = std::io::pipe().unwrap();
        writeln!(feed, "{}", serde_json::to_string(&job).unwrap()).unwrap();
        let server = StreamServer {
            stream_key: "guild:1:2:3".into(),
            rtc_server_id: "10".into(),
            endpoint: format!("ws://127.0.0.1:{ws_port}"),
            token: "tok".into(),
            session_id: "sess".into(),
            user_id: "3".into(),
        };
        writeln!(
            feed,
            "{}",
            serde_json::to_string(&Control::Send(server)).unwrap()
        )
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        // Start from Off locally so we prove `serve()` applies the IPC Job::Share.network (AutoTurkey)!
        yapfast_discord::net::set_bypass_mode(yapfast_discord::connectivity::BypassMode::Off);
        let serving = std::thread::spawn(move || {
            serve(Box::new(BufReader::new(input)), &mut |report| {
                let _ = tx.send(report);
            });
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_streaming = false;
        while Instant::now() < deadline {
            if let Ok(report) = rx.recv_timeout(Duration::from_millis(50))
                && matches!(report, Report::Streaming)
            {
                saw_streaming = true;
            }
            if saw_streaming && media_packets_received.load(Ordering::Relaxed) >= 3 {
                break;
            }
        }
        writeln!(feed, "stop").unwrap();
        serving.join().unwrap();

        assert!(
            primed_recovered.load(Ordering::Relaxed),
            "share worker must recover UDP via automatic Drover priming from Job.network"
        );
        assert!(saw_streaming, "share worker must reach Report::Streaming");
        assert!(
            media_packets_received.load(Ordering::Relaxed) >= 3,
            "share worker must transmit actual encrypted outbound RTP video packets"
        );
        assert!(
            yapfast_discord::net::connectivity_snapshot().voice_media_outbound,
            "outbound media flow must be confirmed in connectivity diagnostics"
        );
    }

    /// Real child-process boundary test exercising `Worker::share` AND `Worker::watch`
    /// (plus replacement worker reconnect!) against a priming-required UDP stream fixture
    /// when `YAPFAST_STREAM_WORKER` points to the compiled `yapfast.exe`.
    #[test]
    fn real_child_process_worker_share_and_watch_primed_udp_parity() {
        let Some(worker_exe) = std::env::var_os("YAPFAST_STREAM_WORKER") else {
            return;
        };
        assert!(
            std::path::Path::new(&worker_exe).is_file(),
            "YAPFAST_STREAM_WORKER must point to an executable"
        );
        use tokio::net::{TcpListener, UdpSocket};

        struct ResetNet;
        impl Drop for ResetNet {
            fn drop(&mut self) {
                yapfast_discord::net::set_proxy(None);
                yapfast_discord::net::set_prime(None);
                yapfast_discord::net::set_bypass_mode(
                    yapfast_discord::connectivity::BypassMode::AutoTurkey,
                );
                yapfast_discord::net::reset_connectivity_session();
            }
        }
        let _reset = ResetNet;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let outbound_pkts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let outbound_bg = outbound_pkts.clone();
        let arrivals = Arc::new(Mutex::new(Vec::<(Instant, u32)>::new()));
        let peer = arrivals.clone();
        let primed_share = Arc::new(AtomicBool::new(false));
        let primed_share_bg = primed_share.clone();

        // Spawn a priming-required share server accepting TWO connections (initial + reconnect).
        let (ws_port, _srv) = rt.block_on(async {
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let udp_port = udp.local_addr().unwrap().port();
            let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_port = ws_listener.local_addr().unwrap().port();
            let key: Vec<u8> = (0u8..32u8).collect();

            let handle = tokio::spawn(async move {
                let udp_task = tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let mut seen: HashMap<u16, Vec<Vec<u8>>> = HashMap::new();
                    let mut accepted: std::collections::HashSet<u16> = Default::default();
                    while let Ok((len, from)) = udp.recv_from(&mut buf).await {
                        if accepted.contains(&from.port()) {
                            if len > 20 {
                                outbound_bg.fetch_add(1, Ordering::Relaxed);
                                if buf[1]&0x80!=0 && u32::from_be_bytes(buf[8..12].try_into().unwrap())==101 {
                                    let stamp=u32::from_be_bytes(buf[4..8].try_into().unwrap());
                                    peer.lock().unwrap().push((Instant::now(),stamp));
                                }
                            }
                            continue;
                        }
                        let list = seen.entry(from.port()).or_default();
                        list.push(buf[..len].to_vec());
                        if len == 74
                            && list.len() >= 3
                            && list[0] == vec![0u8]
                            && list[1] == vec![1u8]
                        {
                            accepted.insert(from.port());
                            primed_share_bg.store(true, Ordering::Relaxed);
                            let mut reply = [0u8; 74];
                            reply[..2].copy_from_slice(&2u16.to_be_bytes());
                            reply[2..4].copy_from_slice(&70u16.to_be_bytes());
                            reply[8..17].copy_from_slice(b"127.0.0.1");
                            reply[72..74].copy_from_slice(&from.port().to_be_bytes());
                            let _ = udp.send_to(&reply, from).await;
                        }
                    }
                });

                for _ in 0..2 {
                    let Ok((mut stream, _)) = ws_listener.accept().await else {
                        break;
                    };
                    let key_ws = key.clone();
                    tokio::spawn(async move {
                        if !test_ws_accept(&mut stream).await {
                            return;
                        }
                        let _ = test_ws_recv_text(&mut stream).await;
                        let _ = test_ws_send_text(
                            &mut stream,
                            r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
                        )
                        .await;
                        let _ = test_ws_send_text(
                            &mut stream,
                            &format!(
                                r#"{{"op":2,"d":{{"ssrc":100,"ip":"127.0.0.1","port":{udp_port},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":101,"rtx_ssrc":102}}]}}}}"#
                            ),
                        )
                        .await;
                        while let Some(t) = test_ws_recv_text(&mut stream).await {
                            if t.contains("\"op\":1") {
                                break;
                            }
                        }
                        let _ = test_ws_send_text(
                            &mut stream,
                            &serde_json::json!({
                                "op": 4,
                                "d": {
                                    "mode": "aead_xchacha20_poly1305_rtpsize",
                                    "secret_key": key_ws,
                                    "video_codec": "H264",
                                    "dave_protocol_version": 0
                                }
                            })
                            .to_string(),
                        )
                        .await;
                        tokio::time::sleep(Duration::from_secs(25)).await;
                    });
                }
                tokio::time::sleep(Duration::from_secs(25)).await;
                udp_task.abort();
            });
            (ws_port, handle)
        });

        let server = StreamServer {
            stream_key: "guild:1:2:3".into(),
            rtc_server_id: "10".into(),
            endpoint: format!("ws://127.0.0.1:{ws_port}"),
            token: "tok".into(),
            session_id: "sess".into(),
            user_id: "3".into(),
        };

        // 1. Real child process with AutoTurkey recovers via primed UDP and forwards status over stdout IPC!
        yapfast_discord::net::set_bypass_mode(
            yapfast_discord::connectivity::BypassMode::AutoTurkey,
        );
        yapfast_discord::net::reset_connectivity_session();
        let quality = StreamQuality {
            resolution: crate::voice::Resolution::P720,
            fps: 15,
            high_quality: false,
        };
        let (mut worker1, _frames1, mut reports1) =
            Worker::share(Source::TestPattern, quality, None).unwrap();
        worker1.send(&server).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut streaming1 = false;
        while Instant::now() < deadline {
            if let Ok(Some(Report::Streaming)) = rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(80), reports1.recv()).await
            }) {
                streaming1 = true;
            }
            if streaming1 && outbound_pkts.load(Ordering::Relaxed) >= 3 {
                break;
            }
        }
        worker1.set_replay_enabled(true).unwrap();
        let sample_rate = |fps: usize| {
            let begin = Instant::now();
            std::thread::sleep(Duration::from_secs(1));
            let end = begin + Duration::from_secs(1);
            let count = arrivals
                .lock()
                .unwrap()
                .iter()
                .filter(|(t, _)| *t >= begin && *t < end)
                .count();
            assert!(
                count.abs_diff(fps) <= (fps / 10).max(1) && count > 0,
                "expected {fps} FPS, received {count}"
            );
        };
        for fps in [1, 60, 13, 30] {
            let before = arrivals.lock().unwrap().len();
            worker1
                .set_effects(VideoFx {
                    enabled: true,
                    fps,
                    ..Default::default()
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            if fps == 60 {
                let count = arrivals.lock().unwrap().len() - before;
                assert!(
                    count > 6,
                    "1 to 60 should not inherit the long sleep: {count}"
                );
            }
            sample_rate(fps as usize);
        }
        worker1
            .set_effects(VideoFx {
                enabled: true,
                fps: 7,
                height: 144,
                damage: 1,
                light: 55,
                ..Default::default()
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let begin = Instant::now();
        std::thread::sleep(Duration::from_secs(5));
        let end = begin + Duration::from_secs(5);
        let stamps = arrivals
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(t, s)| (*t >= begin && *t < end).then_some(*s))
            .collect::<Vec<_>>();
        assert!(
            stamps.len().abs_diff(35) <= 1,
            "7 FPS over 5 seconds: {}",
            stamps.len()
        );
        assert!(stamps.windows(2).all(|p| p[1] != p[0]));
        let dir = tempfile::tempdir().unwrap();
        let mut history = crate::conversation::History::default();
        history.configure(
            true,
            crate::media_fx::CallFx {
                mic: true,
                game: false,
                ..Default::default()
            },
        );
        let signal = std::array::from_fn(|i| {
            (i as f32 * std::f32::consts::TAU * 650. / 48000.).sin() * 0.15
        });
        for i in 0..200 {
            history.push(begin + Duration::from_millis(i * 20), true, &signal);
        }
        worker1
            .save_conversation(dir.path().join("share"), history.snapshot(end))
            .unwrap();
        worker1.set_effects(VideoFx::default()).unwrap();
        let saved = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(report) = reports1.recv().await {
                    match report {
                        Report::ClipSaved { path, .. } => return path,
                        Report::ClipFailed { error } => panic!("{error}"),
                        _ => {}
                    }
                }
                panic!("worker closed");
            })
            .await
            .unwrap()
        });
        let mut video =
            crate::video::Video::open(std::io::Cursor::new(std::fs::read(saved).unwrap()), true)
                .unwrap();
        assert_eq!((video.width, video.height), (256, 144));
        let (mut frames, mut heard) = (0, 0usize);
        loop {
            match video.decode().unwrap() {
                crate::video::Next::Picture(_) => frames += 1,
                crate::video::Next::Sound(_) => {
                    heard += video
                        .sound()
                        .samples
                        .iter()
                        .filter(|s| s.abs() > 0.025)
                        .count()
                }
                crate::video::Next::End => break,
            }
        }
        assert!(
            frames >= 34 && heard > 48000,
            "{frames} frames, {heard} non-silent samples"
        );
        std::thread::sleep(Duration::from_millis(300));
        sample_rate(quality.fps as usize);
        drop(worker1);
        assert!(primed_share.load(Ordering::Relaxed));
        assert!(
            streaming1,
            "real child share worker must reach Report::Streaming"
        );
        assert!(outbound_pkts.load(Ordering::Relaxed) >= 3);
        let snap = yapfast_discord::net::connectivity_snapshot();
        assert!(
            snap.voice_media_outbound,
            "parent diagnostics must receive outbound media confirmation from child process: {snap:?}"
        );

        // 2. Replacement worker spawned after restart also carries effective mode & streams frames!
        let before_reconnect = outbound_pkts.load(Ordering::Relaxed);
        let (mut worker2, _frames2, mut reports2) =
            Worker::share(Source::TestPattern, quality, None).unwrap();
        worker2.send(&server).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut streaming2 = false;
        while Instant::now() < deadline {
            if let Ok(Some(Report::Streaming)) = rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(80), reports2.recv()).await
            }) {
                streaming2 = true;
            }
            if streaming2 && outbound_pkts.load(Ordering::Relaxed) >= before_reconnect + 3 {
                break;
            }
        }
        drop(worker2);
        assert!(
            streaming2,
            "replacement child share worker must also recover and stream"
        );

        // 3. Real child Watch worker: Off fails UDP discovery; AutoTurkey recovers via
        //    Drover priming and decodes actual H.264 video frames into shared Frames!
        let mut enc = Encoder::new(Codec::H264, 64, 64, 15, 300, Effort::Light, false).unwrap();
        let rgba = vec![180u8; 64 * 64 * 4];
        let mut h264_idr = Vec::new();
        for pts in 0..5u64 {
            if let Ok(Some(pkt)) = enc.encode(&rgba, pts * 6000, true) {
                h264_idr = pkt.data.to_vec();
                break;
            }
        }
        assert!(!h264_idr.is_empty(), "test H264 IDR frame must encode");

        let primed_watch = Arc::new(AtomicBool::new(false));
        let primed_watch_bg = primed_watch.clone();
        let h264_shared = Arc::new(h264_idr);

        let (watch_ws_port, _watch_srv) = rt.block_on(async {
            let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let udp_port = udp.local_addr().unwrap().port();
            let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let ws_port = ws_listener.local_addr().unwrap().port();
            let key: Vec<u8> = (0u8..32u8).collect();

            let handle = tokio::spawn(async move {
                let udp_rx = udp.clone();
                let h264_for_udp = h264_shared.clone();
                let key_udp = key.clone();
                let udp_task = tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let mut seen: HashMap<u16, Vec<Vec<u8>>> = HashMap::new();
                    while let Ok((len, from)) = udp_rx.recv_from(&mut buf).await {
                        let list = seen.entry(from.port()).or_default();
                        list.push(buf[..len].to_vec());
                        if len == 74
                            && list.len() >= 3
                            && list[0] == vec![0u8]
                            && list[1] == vec![1u8]
                        {
                            primed_watch_bg.store(true, Ordering::Relaxed);
                            let mut reply = [0u8; 74];
                            reply[..2].copy_from_slice(&2u16.to_be_bytes());
                            reply[2..4].copy_from_slice(&70u16.to_be_bytes());
                            reply[8..17].copy_from_slice(b"127.0.0.1");
                            reply[72..74].copy_from_slice(&from.port().to_be_bytes());
                            let _ = udp_rx.send_to(&reply, from).await;

                            // Stream sealed H.264 IDR frames over UDP to the recovered watch client!
                            let udp_tx = udp_rx.clone();
                            let frame_data = h264_for_udp.clone();
                            let key_send = key_udp.clone();
                            tokio::spawn(async move {
                                let mut transport = yapfast_discord::rtp::Transport::new(
                                    "aead_xchacha20_poly1305_rtpsize",
                                    &key_send,
                                )
                                .unwrap();
                                let mut packetizer =
                                    yapfast_discord::rtp::Packetizer::new(501, Codec::H264);
                                tokio::time::sleep(Duration::from_millis(80)).await;
                                for n in 0..30u32 {
                                    let pkts = packetizer.packets(&frame_data, n * 6000, true);
                                    for mut p in pkts {
                                        let clear =
                                            yapfast_discord::rtp::rtp_clear_len(&p).unwrap_or(12);
                                        if transport.seal(&mut p, clear).is_ok() {
                                            let _ = udp_tx.send_to(&p, from).await;
                                        }
                                    }
                                    tokio::time::sleep(Duration::from_millis(40)).await;
                                }
                            });
                        }
                    }
                });

                for _ in 0..2 {
                    let Ok((mut stream, _)) = ws_listener.accept().await else {
                        break;
                    };
                    let key_ws = key.clone();
                    tokio::spawn(async move {
                        if !test_ws_accept(&mut stream).await {
                            return;
                        }
                        let _ = test_ws_recv_text(&mut stream).await;
                        let _ = test_ws_send_text(
                            &mut stream,
                            r#"{"op":8,"d":{"heartbeat_interval":41250}}"#,
                        )
                        .await;
                        let _ = test_ws_send_text(
                            &mut stream,
                            &format!(
                                r#"{{"op":2,"d":{{"ssrc":200,"ip":"127.0.0.1","port":{udp_port},"modes":["aead_xchacha20_poly1305_rtpsize"],"streams":[{{"ssrc":201,"rtx_ssrc":202}}]}}}}"#
                            ),
                        )
                        .await;
                        while let Some(t) = test_ws_recv_text(&mut stream).await {
                            if t.contains("\"op\":1") {
                                break;
                            }
                        }
                        let _ = test_ws_send_text(
                            &mut stream,
                            &serde_json::json!({
                                "op": 4,
                                "d": {
                                    "mode": "aead_xchacha20_poly1305_rtpsize",
                                    "secret_key": key_ws,
                                    "video_codec": "H264",
                                    "dave_protocol_version": 0
                                }
                            })
                            .to_string(),
                        )
                        .await;
                        // Announce streamer's H.264 video SSRC 501 (op 12)
                        let _ = test_ws_send_text(
                            &mut stream,
                            &serde_json::json!({
                                "op": 12,
                                "d": {
                                    "user_id": "99",
                                    "audio_ssrc": 500,
                                    "video_ssrc": 501,
                                    "streams": [{"type": "screen", "ssrc": 501, "rtx_ssrc": 502, "rid": "100", "active": true}]
                                }
                            })
                            .to_string(),
                        )
                        .await;
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    });
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
                udp_task.abort();
            });
            (ws_port, handle)
        });

        let watch_server = StreamServer {
            stream_key: "guild:1:2:99".into(),
            rtc_server_id: "20".into(),
            endpoint: format!("ws://127.0.0.1:{watch_ws_port}"),
            token: "tok".into(),
            session_id: "sess".into(),
            user_id: "3".into(),
        };

        // Off mode fails UDP discovery on the real child watch worker.
        yapfast_discord::net::set_bypass_mode(yapfast_discord::connectivity::BypassMode::Off);
        yapfast_discord::net::reset_connectivity_session();
        let (_w_off, _f_off, mut r_off) =
            Worker::watch(&watch_server, None, true, 0.0, false).unwrap();
        let off_deadline = Instant::now() + Duration::from_secs(10);
        let mut off_ended_err = false;
        while Instant::now() < off_deadline {
            if let Ok(Some(report)) = rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(100), r_off.recv()).await
            }) {
                match report {
                    Report::ReconnectWatch { reason } => {
                        assert!(
                            reason.contains("address discovery") || !reason.is_empty(),
                            "unexpected watch failure reason: {reason:?}"
                        );
                        off_ended_err = true;
                        break;
                    }
                    Report::Ended { error: Some(_) } => {
                        off_ended_err = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            off_ended_err,
            "child watch worker with Off mode must fail UDP discovery"
        );
        assert!(
            !primed_watch.load(Ordering::Relaxed),
            "Off mode must not send Drover priming packets"
        );

        // AutoTurkey recovers via Drover priming and delivers real decoded video frames!
        yapfast_discord::net::set_bypass_mode(
            yapfast_discord::connectivity::BypassMode::AutoTurkey,
        );
        yapfast_discord::net::reset_connectivity_session();
        let (_w_auto, frames_auto, mut r_auto) =
            Worker::watch(&watch_server, None, true, 0.0, false).unwrap();
        let auto_deadline = Instant::now() + Duration::from_secs(12);
        let mut watch_streaming = false;
        let mut decoded_frame = false;
        while Instant::now() < auto_deadline {
            if let Ok(Some(Report::Streaming)) = rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(60), r_auto.recv()).await
            }) {
                watch_streaming = true;
            }
            if frames_auto
                .take_stream(|w, h, bytes, i420| {
                    w > 0 && h > 0 && (!bytes.is_empty() || i420.is_some())
                })
                .unwrap_or(false)
            {
                decoded_frame = true;
            }
            if watch_streaming && decoded_frame {
                break;
            }
        }
        assert!(primed_watch.load(Ordering::Relaxed));
        assert!(
            watch_streaming,
            "real child watch worker must reach Report::Streaming"
        );
        assert!(
            decoded_frame,
            "real child watch worker must deliver decoded video frames after UDP recovery"
        );
        let snap_watch = yapfast_discord::net::connectivity_snapshot();
        assert!(
            snap_watch.voice_media_inbound,
            "parent diagnostics must receive inbound media confirmation from child watch worker: {snap_watch:?}"
        );
    }
}
