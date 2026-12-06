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
    io::{BufRead, BufReader, Write},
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
    stream_connection::{self, Link, StreamReceiver, StreamSender},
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

#[cfg(all(windows, hwenc))]
mod windows_capture;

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
const PLAY_WIDTH: u32 = 2560;
const PLAY_HEIGHT: u32 = 1440;
/// The largest preview Discord shows of a stream, and how often Yapfast
/// refreshes it while streaming (with adaptive 429 backoff in `discord_voice`).
const THUMBNAIL_WIDTH: u32 = 512;
const THUMBNAIL_HEIGHT: u32 = 288;
const THUMBNAIL_EVERY: Duration = Duration::from_secs(10);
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
    /// Send the video to the server Discord started the stream on.
    Send(StreamServer),
    /// Share this screen or window in place of the one shared, once it gives
    /// a picture; where [`portal_picks`], what the system's dialog picks. The
    /// stream goes on with the one shared until then, and when the dialog is
    /// cancelled.
    Switch(Source),
    /// Updates which sibling `Worker::play` process's audio joins the stream.
    IncludeAudioPid(Option<u32>),
    /// Suppress or resume generating static preview thumbnails while sharing.
    HidePreview(bool),
    /// Play a watched stream's sound, or not, as being deafened changes.
    Hear(bool),
    /// Play a watched stream's or a video's sound this loud.
    Volume(f32),
    /// Tells a watching worker whether Discord marks the watched stream as paused.
    StreamPaused(bool),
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
    let mut output = std::io::stdout();
    serve(Box::new(BufReader::new(std::io::stdin())), &mut |report| {
        // Yapfast is gone if this fails; the job ends when its input closes.
        let _ = writeln!(
            output,
            "{}",
            serde_json::to_string(&report).unwrap_or_default()
        );
        let _ = output.flush();
    });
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
            frames,
            width,
            height,
            fps,
            effort,
            hardware,
            include_audio_pid,
            enhanced_preview,
            hide_preview,
        } => {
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
                fps,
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
        } => {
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
    /// When the stream connection ended, while Discord may still name a
    /// server it moved the stream to.
    lost: Option<Instant>,
    rgba_scratch: Vec<u8>,
}

struct Video {
    sender: StreamSender,
    encoder: Encoder,
    #[cfg(all(windows, hwenc))]
    gpu: Option<Arc<windows_capture::Gpu>>,
    /// Other applications' and internal player's sound, while sharing a screen.
    sound: Option<stream_audio::Capture>,
    /// When the stream last reported how it goes out, and the bytes it had
    /// sent then.
    measured: (Instant, u64),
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
    fn write_preview(&mut self, picture: &I420Buffer) {
        if self.writer.preview_ready(self.last_local_preview) && self.writer.begin_preview_frame() {
            self.last_local_preview = Some(Instant::now());
            let (width, height) = fit(
                picture.width(),
                picture.height(),
                self.preview_bounds.0,
                self.preview_bounds.1,
            );
            self.writer
                .write_video(as_i420(picture), width, height, &mut self.rgba_scratch);
        }
    }

    /// Takes a frame at the size it's sent: the preview shows it, scaled
    /// down to fit, and Discord gets it once the stream has a server.
    fn frame(&mut self, picture: &mut I420Buffer) -> Result<()> {
        self.write_preview(picture);
        self.write_thumbnail(picture);
        self.submit(Input::I420(picture))
    }

    fn write_thumbnail(&mut self, picture: &I420Buffer) {
        if self.hide_preview {
            self.preview_due = None;
            self.thumbnail = None;
            return;
        }
        if self.preview_due.is_some_and(|due| due <= Instant::now()) && !is_black(picture) {
            match thumbnail(picture, &mut self.rgba_scratch) {
                Ok(thumbnail) => self.thumbnail = Some(thumbnail),
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "could not make a preview")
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
                stream_audio::Capture::start(sender.sound(), self.include_audio_pid)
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
        let encoder_recreated = resized || changed_input || codec != video.encoder.codec();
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
        let keyframe = video.sender.take_keyframe_request() || encoder_recreated;
        let codec = video.encoder.codec();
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
            Ok(Some(frame)) => video.sender.send(stream_connection::Frame {
                data: frame.data.to_vec(),
                codec,
                timestamp: pts as u32,
                keyframe: frame.keyframe,
            }),
            Ok(None) => {}
            // Only the GPU encodes AV1 and H265: Discord chooses another
            // codec instead, which the next frame encodes.
            Err(error) if codec != stream_connection::SEND_CODEC => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    ?codec,
                    "the GPU's encoder failed"
                );
                video.sender.withdraw(codec);
            }
            Err(error) => return Err(error),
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
        let mut switch = None;
        while let Ok(control) = self.controls.try_recv() {
            match control {
                Control::Send(server) => self.server = Some(server),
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
                    } else if self.streaming {
                        self.preview_due = Some(Instant::now());
                    }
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

/// A preview of a picture as Discord's client makes one: scaled down to fit
/// 512 by 288, a JPEG as a data URI.
fn thumbnail(picture: &I420Buffer, scratch: &mut Vec<u8>) -> Result<String> {
    use base64::Engine;
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
    let (width, height) = fit(
        picture.width(),
        picture.height(),
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
    );
    let pixel_count = width as usize * height as usize;
    let mut rgba = vec![0; pixel_count * 4];
    as_i420(picture).to_rgba(scratch, &mut rgba, width, height);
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
                Duration::from_millis(450),
                Duration::from_millis(2000),
                Duration::from_secs(5),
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
        if self.stage < 1 && stalled_for >= keyframe {
            self.stage = 1;
            Some(StallAction::RequestKeyframe)
        } else if self.stage < 2 && stalled_for >= reset {
            self.stage = 2;
            Some(StallAction::ResetPipeline)
        } else if self.stage < 3 && stalled_for >= reconnect {
            self.stage = 3;
            Some(StallAction::ReconnectWatch)
        } else {
            None
        }
    }
}

struct WatchState {
    max_width: u32,
    max_height: u32,
    decoder_has_picture: bool,
    decoder_needs_h264_params: bool,
    decoder_needs_hevc_params: bool,
    consecutive_failures: u32,
    frames_fed_since_picture: u32,
    recovered_count: u64,
    soft_pli_count: u64,
    hard_pli_count: u64,
    failures: u64,
    corrupt_count: u64,
    flush_count: u64,
    shown: bool,
    reconnecting_reported: bool,
    started: Instant,
    last_picture: Instant,
    last_rtp_timestamp: Option<u32>,
    last_taken_frames: u64,
    last_taken_at: Instant,
    published: u64,
    stats_at: Instant,
    stats_frames: u32,
    stats_bytes: u64,
    stats_taken_base: u64,
    scratch: Vec<u8>,
}

impl WatchState {
    #[allow(clippy::too_many_arguments)]
    fn publish(
        &mut self,
        picture: crate::decode::Picture<'_>,
        codec: Codec,
        keyframe: bool,
        rtp_timestamp: Option<u32>,
        wait_rx_us: u64,
        decode_us: u32,
        receiver: &mut StreamReceiver,
        writer: &mut Writer,
        stall: &mut WatchStallMonitor,
        stop: &AtomicBool,
        report: &mut dyn FnMut(Report),
    ) {
        self.decoder_has_picture = true;
        self.decoder_needs_h264_params = false;
        self.decoder_needs_hevc_params = false;
        self.consecutive_failures = 0;
        self.frames_fed_since_picture = 0;
        receiver.note_decoded();
        if picture.recovered {
            self.recovered_count += 1;
            self.soft_pli_count += 1;
            receiver.request_soft_keyframe();
        }

        // Smooth out burst releases (from reorder recovery or frame-threaded drain)
        // when the UI converter is actively consuming frames, without adding latency
        // in steady-state playback where `has_fresh()` is already false.
        let pace_started = Instant::now();
        let taken_now = writer.taken_frames();
        if taken_now != self.last_taken_frames {
            self.last_taken_frames = taken_now;
            self.last_taken_at = pace_started;
        }
        if self.published > 0
            && writer.has_fresh()
            && self.last_taken_at.elapsed() < Duration::from_millis(100)
        {
            let target_ms = match (self.last_rtp_timestamp, rtp_timestamp) {
                (Some(prev), Some(curr)) => {
                    let ticks = curr.wrapping_sub(prev);
                    if ticks > 0 && ticks <= 90_000 {
                        u64::from((ticks / 90).clamp(4, 33))
                    } else {
                        16
                    }
                }
                _ => 16,
            };
            let elapsed = pace_started.saturating_duration_since(self.last_picture);
            let target = Duration::from_millis(target_ms);
            if elapsed < target {
                let cap = (target - elapsed).min(Duration::from_millis(12));
                let deadline = pace_started + cap;
                while writer.has_fresh() && !stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    std::thread::sleep((deadline - now).min(Duration::from_millis(2)));
                }
            }
        }
        let pace_us = pace_started.elapsed().as_micros() as u64;
        if let Some(ts) = rtp_timestamp {
            self.last_rtp_timestamp = Some(ts);
        }

        let (width, height) = (picture.width, picture.height);
        let write_started = Instant::now();
        if writer.fits(width, height) && width <= self.max_width && height <= self.max_height {
            writer.write_video(picture.i420(), width, height, &mut self.scratch);
        } else {
            let (width, height) = fit(width, height, self.max_width, self.max_height);
            writer.write_video(picture.i420(), width, height, &mut self.scratch);
        }
        let write_us = write_started.elapsed().as_micros() as u64;
        let now_picture = Instant::now();
        let gap = now_picture.saturating_duration_since(self.last_picture);
        self.last_picture = now_picture;
        stall.note_picture(now_picture, receiver.telemetry());
        if !self.shown {
            self.shown = true;
            self.reconnecting_reported = false;
            tracing::info!(width, height, ?codec, "showing the stream");
            report(Report::Streaming);
            tracing::info!(
                target: "yapfast_stream",
                elapsed_ms = self.started.elapsed().as_millis() as u64,
                width,
                height,
                ?codec,
                "stream first frame"
            );
        }
        self.published += 1;
        self.stats_frames = self.stats_frames.saturating_add(1);
        let stats_elapsed = now_picture.saturating_duration_since(self.stats_at);
        if stats_elapsed >= Duration::from_secs(1) {
            let elapsed_ms = stats_elapsed.as_millis().max(1) as u64;
            let taken_now = writer.taken_frames();
            let taken_delta = taken_now.saturating_sub(self.stats_taken_base);
            self.stats_taken_base = taken_now;
            let measured_frames = if taken_delta > 0 {
                taken_delta.min(u64::from(self.stats_frames))
            } else {
                u64::from(self.stats_frames)
            };
            let fps = ((measured_frames * 1000 + elapsed_ms / 2) / elapsed_ms) as u32;
            let kbps = (self.stats_bytes.saturating_mul(8) / elapsed_ms) as u32;
            let codec_name = match codec {
                Codec::H264 => "H264",
                Codec::H265 => "H265",
                Codec::Vp8 => "VP8",
                Codec::Av1 => "AV1",
            };
            report(Report::Watching(crate::voice::WatchStats {
                codec: codec_name.into(),
                width,
                height,
                fps,
                kbps,
            }));
            self.stats_at = now_picture;
            self.stats_frames = 0;
            self.stats_bytes = 0;
        }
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

/// Shows someone's stream: whole frames from the connection, decoded, then
/// scaled down if they don't fit, and plays its sound.
fn watch(
    server: StreamServer,
    mut writer: Writer,
    (max_width, max_height): (u32, u32),
    sound: Sound,
    paused: bool,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    let mut receiver = StreamReceiver::start(server, crate::decode::DECODES.to_vec())?;
    receiver.track_decoded();
    receiver.set_paused(paused);
    let _player = receiver.take_sounds().and_then(|sounds| {
        stream_audio::Player::start(
            sounds,
            sound.speakers,
            sound.hearing.clone(),
            sound.volume.clone(),
        )
        .inspect_err(|error| tracing::warn!(error = format!("{error:#}"), "watching without sound"))
        .ok()
    });
    let mut decoder: Option<Decoder> = None;
    let mut needs_flush = false;
    let mut in_flight = 0u32;
    let mut last_feed_at = Instant::now();
    let mut last_params: Option<Vec<u8>> = None;
    let mut h264_params = crate::decode::H264ParamCache::default();
    let mut h264_param_buf: Vec<u8> = Vec::new();
    let mut hevc_params = crate::decode::HevcParamCache::default();
    let mut hevc_param_buf: Vec<u8> = Vec::new();
    let mut waiting = true;
    let mut eagain_count = 0u64;
    let mut rasl_skipped = 0u64;
    let mut decode_us_samples: Vec<u32> = Vec::with_capacity(300);
    let started = Instant::now();
    let mut measured = started;
    let mut stall = WatchStallMonitor::new(started, receiver.telemetry());
    stall.set_paused(paused, receiver.telemetry());
    let mut input = 0u64;
    let mut last_codec = Codec::H264;
    let initial_taken = writer.taken_frames();
    let mut state = WatchState {
        max_width,
        max_height,
        decoder_has_picture: false,
        decoder_needs_h264_params: false,
        decoder_needs_hevc_params: false,
        consecutive_failures: 0,
        frames_fed_since_picture: 0,
        recovered_count: 0,
        soft_pli_count: 0,
        hard_pli_count: 0,
        failures: 0,
        corrupt_count: 0,
        flush_count: 0,
        shown: false,
        reconnecting_reported: false,
        started,
        last_picture: started,
        last_rtp_timestamp: None,
        last_taken_frames: initial_taken,
        last_taken_at: started,
        published: 0,
        stats_at: started,
        stats_frames: 0,
        stats_bytes: 0,
        stats_taken_base: initial_taken,
        scratch: Vec::new(),
    };
    while !stop.load(Ordering::Relaxed) {
        while let Ok(control) = sound.controls.try_recv() {
            match control {
                Control::Hear(hearing) => sound.hearing.store(hearing, Ordering::Relaxed),
                Control::Volume(volume) => sound.volume.set(volume),
                Control::StreamPaused(paused) => {
                    receiver.set_paused(paused);
                    stall.set_paused(paused, receiver.telemetry());
                }
                _ => {}
            }
        }
        let now = Instant::now();
        let telemetry = receiver.telemetry();
        match stall.poll(now, state.shown, state.frames_fed_since_picture, telemetry) {
            Some(StallAction::RequestKeyframe) => {
                tracing::info!(
                    target: "yapfast_stream",
                    frames_fed = state.frames_fed_since_picture,
                    video_pkts = telemetry.0,
                    audio_pkts = telemetry.1,
                    errors = telemetry.2,
                    "watched stream video stalled (stage 1); requesting keyframe via PLI/FIR"
                );
                receiver.request_keyframe();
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
                    last_params = None;
                    needs_flush = false;
                } else if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                    state.flush_count += 1;
                    needs_flush = false;
                }
                in_flight = 0;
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
                hard_plis = state.hard_pli_count,
                in_flight,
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
                report(Report::WatchReconnecting);
            }
            Link::Connected if state.reconnecting_reported => {
                state.reconnecting_reported = false;
                if state.shown {
                    report(Report::Streaming);
                }
            }
            Link::Ended(reason) => {
                report(Report::ReconnectWatch { reason });
                return Ok(());
            }
            _ => {}
        }
        let rx_timeout =
            if in_flight > 0 && decoder.as_ref().is_some_and(Decoder::is_frame_threaded) {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(50)
            };
        let rx_started = Instant::now();
        let Some(frame) = receiver.next(rx_timeout) else {
            // When a static screen pauses new packets, synchronously drain any
            // in-flight frame-threaded pictures without flushing DPB references.
            if in_flight > 0
                && last_feed_at.elapsed() >= Duration::from_millis(20)
                && let Some(dec) = decoder.as_mut()
                && dec.is_frame_threaded()
            {
                let mut drained = false;
                loop {
                    let drain_started = Instant::now();
                    match dec.receive_sync() {
                        Ok(Some(picture)) => {
                            let drain_us = drain_started
                                .elapsed()
                                .as_micros()
                                .min(u128::from(u32::MAX))
                                as u32;
                            in_flight = in_flight.saturating_sub(1);
                            drained = true;
                            state.publish(
                                picture,
                                last_codec,
                                false,
                                None,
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
                            if !drained {
                                in_flight = 0;
                            }
                            break;
                        }
                        Err(_) => {
                            in_flight = 0;
                            break;
                        }
                    }
                }
            }
            continue;
        };
        let wait_rx_us = rx_started.elapsed().as_micros() as u64;
        state.stats_bytes = state.stats_bytes.saturating_add(frame.data.len() as u64);
        let codec_changed = decoder
            .as_ref()
            .is_none_or(|decoder| decoder.codec() != frame.codec);
        if (waiting || codec_changed) && !frame.keyframe {
            continue;
        }
        if codec_changed {
            let switched_kind = decoder.as_ref().is_some_and(|d| d.codec() != frame.codec);
            decoder = Some(Decoder::for_stream(frame.codec)?);
            in_flight = 0;
            state.decoder_has_picture = false;
            needs_flush = false;
            last_params = None;
            state.last_rtp_timestamp = None;
            if switched_kind || frame.codec != Codec::H264 {
                h264_params.clear();
                state.decoder_needs_h264_params = false;
            }
            if switched_kind || frame.codec != Codec::H265 {
                hevc_params.clear();
                state.decoder_needs_hevc_params = false;
            }
        }
        last_codec = frame.codec;
        if frame.keyframe {
            if frame.codec == Codec::H264 {
                if h264_params.update(&frame.data) {
                    needs_flush = true;
                }
            } else if frame.codec == Codec::H265 {
                if hevc_params.update(&frame.data) {
                    needs_flush = true;
                }
            } else if let Some(params) =
                crate::decode::extract_stream_params(frame.codec, &frame.data)
                && last_params.as_deref() != Some(params.as_slice())
            {
                if last_params.is_some() {
                    needs_flush = true;
                }
                last_params = Some(params);
            }
            if needs_flush {
                if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                    state.flush_count += 1;
                }
                in_flight = 0;
                needs_flush = false;
            }
        }
        waiting = false;
        input += 1;
        last_feed_at = Instant::now();
        state.frames_fed_since_picture = state.frames_fed_since_picture.saturating_add(1);
        let decode_input = if frame.codec == Codec::H264
            && frame.keyframe
            && state.decoder_needs_h264_params
        {
            h264_params.prepend_missing(&frame.data, &mut h264_param_buf)
        } else if frame.codec == Codec::H265 && frame.keyframe && state.decoder_needs_hevc_params {
            hevc_params.prepend_missing(&frame.data, &mut hevc_param_buf)
        } else {
            frame.data.as_slice()
        };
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
                state.publish(
                    picture,
                    frame.codec,
                    frame.keyframe,
                    Some(frame.timestamp),
                    wait_rx_us,
                    decode_us,
                    &mut receiver,
                    &mut writer,
                    &mut stall,
                    stop,
                    report,
                );
                // Drain any additional buffered frames without discarding them.
                while let Ok(Some(extra)) = dec.receive() {
                    in_flight = in_flight.saturating_sub(1);
                    state.publish(
                        extra,
                        frame.codec,
                        false,
                        None,
                        0,
                        0,
                        &mut receiver,
                        &mut writer,
                        &mut stall,
                        stop,
                        report,
                    );
                }
            }
            Ok(None) => {
                eagain_count += 1;
                in_flight = in_flight.saturating_add(1);
                // On the very first keyframe of a frame-threaded decoder, drain
                // synchronously so the picture displays immediately with DPB intact.
                if !state.shown && dec.is_frame_threaded() {
                    let sync_started = Instant::now();
                    while let Ok(Some(picture)) = dec.receive_sync() {
                        let sync_us =
                            sync_started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
                        in_flight = in_flight.saturating_sub(1);
                        state.publish(
                            picture,
                            frame.codec,
                            frame.keyframe,
                            Some(frame.timestamp),
                            wait_rx_us,
                            decode_us.saturating_add(sync_us),
                            &mut receiver,
                            &mut writer,
                            &mut stall,
                            stop,
                            report,
                        );
                    }
                }
                continue;
            }
            Err(error) => {
                let is_corrupt = crate::decode::is_corrupt_frame(&error);
                if is_corrupt {
                    state.corrupt_count += 1;
                }
                if crate::decode::is_unsupported_format(&error) {
                    state.failures += 1;
                    decoder = None;
                    in_flight = 0;
                    state.decoder_has_picture = false;
                    state.decoder_needs_h264_params = false;
                    state.decoder_needs_hevc_params = false;
                    last_params = None;
                    h264_params.clear();
                    hevc_params.clear();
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
                // On isolated H264/H265 glitches during live playback, request a soft PLI
                // without flushing or freezing playback so intact follow-up frames continue.
                if matches!(frame.codec, Codec::H264 | Codec::H265)
                    && state.decoder_has_picture
                    && state.consecutive_failures <= 2
                {
                    state.soft_pli_count += 1;
                    receiver.request_soft_keyframe();
                    continue;
                }
                // Hold the last clean picture on screen and flush stale references
                // until a fresh keyframe arrives via immediate PLI+FIR.
                waiting = true;
                needs_flush = true;
                if state.consecutive_failures >= 4
                    || (!state.decoder_has_picture && frame.codec != Codec::H264)
                {
                    decoder = None;
                    in_flight = 0;
                    state.decoder_has_picture = false;
                    state.decoder_needs_h264_params = frame.codec == Codec::H264;
                    state.decoder_needs_hevc_params = frame.codec == Codec::H265;
                    last_params = None;
                    needs_flush = false;
                } else if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                    in_flight = 0;
                    state.flush_count += 1;
                }
                state.hard_pli_count += 1;
                receiver.request_keyframe();
                continue;
            }
        }
    }
    Ok(())
}

/// Sleeps until the next frame is due, or returns false once told to stop.
fn next_frame(started: Instant, frame: u64, fps: u32, stop: &AtomicBool) -> bool {
    let due = started + Duration::from_secs(frame) / fps;
    if let Some(wait) = due.checked_duration_since(Instant::now()) {
        std::thread::sleep(wait);
    }
    !stop.load(Ordering::Relaxed)
}

/// A late capture can run now, then resumes the original cadence. An old
/// deadline must not trigger a burst of extra requests to the capturer.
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
    report(Report::Sharing { width, height });
    let started = Instant::now();
    let mut frame = 0u64;
    let mut rgba = vec![0; (width * height * 4) as usize];
    let mut picture = I420Buffer::new(width, height);
    while next_frame(started, frame, sink.fps, stop) {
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
        sink.frame(&mut picture)?;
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
                    tracing::warn!(error = format!("{error:#}"), "using CPU desktop capture")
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
    let fps = sink.fps;
    let sink = Arc::new(Mutex::new(sink));
    let mut capture = Capture::start(source, &sink, max_width, max_height)?;
    // A screen, window or camera to share in its place, until it gives a
    // picture.
    let mut switching: Option<Capture> = None;
    let started = Instant::now();
    let mut frame = 0u64;
    let mut reported = None;
    while next_frame(started, frame, fps, stop) {
        frame = next_capture_index(frame, started.elapsed(), fps);
        run_glib();
        capture.capture_frame();
        if let Some(next) = &mut switching {
            next.capture_frame();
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
        if seen.size != reported
            && let Some((width, height)) = seen.size
        {
            reported = seen.size;
            report(Report::Sharing { width, height });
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
            if sink.writer.preview_refresh_requested()
                && let Some(picture) = seen.last_desktop_picture()
            {
                sink.write_preview(picture);
            }
            drop(seen);
            sink.check(report)?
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
                    let size = fit(width, height, max_width, max_height);
                    let shown = scale_i420_into(picture, scaled, size.0, size.1);
                    if let Some(started) = scale_started {
                        eprintln!(
                            "go-live profile stage=scale us={}",
                            started.elapsed().as_micros()
                        );
                    }
                    let taken = into
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .frame(shown);
                    match taken {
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
                let fitted = fit(size.0, size.1, max_width, max_height);
                let shown = scale_i420_into(picture, &mut scaled, fitted.0, fitted.1);
                let taken = into
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .frame(shown);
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

/// Yapfast's handle on a running worker. Dropping it stops the worker.
pub struct Worker {
    /// Shared with the thread reading its reports, which waits on it when
    /// it ends without saying so.
    child: Arc<Mutex<Child>>,
    stdin: Option<ChildStdin>,
    /// Ensures Windows kills the worker immediately if the parent process
    /// exits or panics without running [`Drop`].
    #[cfg(windows)]
    _job: Option<ProcessJob>,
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
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .id()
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
        };
        let (worker, reports) = Self::start(&job)?;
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
        };
        let (worker, reports) = Self::start(&job)?;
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

    /// Hands the worker the server Discord started the stream on.
    pub fn send(&mut self, server: &StreamServer) -> Result<()> {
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

    fn control(&mut self, control: &Control) -> Result<()> {
        let line = serde_json::to_string(control)?;
        let stdin = self
            .stdin
            .as_mut()
            .context("the stream worker has stopped")?;
        writeln!(stdin, "{line}").context("could not reach the stream worker")?;
        Ok(())
    }

    fn start(job: &Job) -> Result<(Self, mpsc::UnboundedReceiver<Report>)> {
        // Tests run from their own binary, so they name Yapfast's.
        let program = match std::env::var_os("YAPFAST_STREAM_WORKER") {
            Some(program) => PathBuf::from(program),
            None => running_yapfast()?,
        };
        let mut child = Command::new(program)
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(crate::logging::for_worker())
            .spawn()
            .context("could not start the stream worker")?;
        #[cfg(windows)]
        let process_job = ProcessJob::attach(&child);
        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let line = match serde_json::to_string(job) {
            Ok(line) => line,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.into());
            }
        };
        if let Some(stdin) = stdin.as_mut()
            && let Err(error) = writeln!(stdin, "{line}")
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("could not reach the stream worker");
        }
        let (reports, receiver) = mpsc::unbounded_channel();
        let unexpected = match job {
            Job::Play { .. } => "The video stopped unexpectedly.",
            _ => "Screen sharing stopped unexpectedly.",
        };
        let child = Arc::new(Mutex::new(child));
        let mut last = Last::new(job);
        let waited = child.clone();
        // The caller's, so a test's logger hears this thread too.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        if let Err(error) = std::thread::Builder::new()
            .name("yapfast-stream-reports".into())
            .spawn(move || {
                let _logging = tracing::dispatcher::set_default(&dispatch);
                let mut ended = false;
                for line in stdout
                    .into_iter()
                    .flat_map(|stdout| BufReader::new(stdout).lines().map_while(Result::ok))
                {
                    match serde_json::from_str::<Report>(&line) {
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
            let mut guard = child
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = guard.kill();
            let _ = guard.wait();
            return Err(error).context("could not start the stream worker");
        }
        Ok((
            Self {
                child,
                stdin,
                #[cfg(windows)]
                _job: process_job,
            },
            receiver,
        ))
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

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(stdin, "stop");
        }
        let mut child = self
            .child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The worker checks for the stop between frames.
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        tracing::warn!("the stream worker didn't stop; ending it");
        let _ = child.kill();
        let _ = child.wait();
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
        };
        let mut report = |_| {};
        assert_eq!(sink.check(&mut report).unwrap(), None);
        controls.send(Control::Switch(Source::Display(1))).unwrap();
        controls.send(Control::Switch(Source::Window(2))).unwrap();
        assert_eq!(sink.check(&mut report).unwrap(), Some(Source::Window(2)));
        assert_eq!(sink.check(&mut report).unwrap(), None);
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
        let thumbnail = sink.thumbnail.take().expect("a preview");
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
        let stdin = child.stdin.take();
        let pid = child.id();
        let worker = Worker {
            child: Arc::new(Mutex::new(child)),
            stdin,
            _job: process_job,
        };
        let started = Instant::now();
        drop(worker);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Worker::drop took too long: {:?}",
            started.elapsed()
        );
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
            monitor.poll(t_static + Duration::from_millis(400), true, 0, (18, 20, 0)),
            None
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(450), true, 0, (20, 20, 0)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_millis(1900), true, 0, (25, 20, 0)),
            None
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_secs(2), true, 0, (30, 20, 0)),
            Some(StallAction::ResetPipeline)
        );
        assert_eq!(
            monitor.poll(t_static + Duration::from_secs(5), true, 0, (40, 20, 0)),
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
            monitor.poll(t1 + Duration::from_millis(450), true, 5, (40, 20, 0)),
            Some(StallAction::RequestKeyframe)
        );

        // Audio and an isolated transport error without video use the slower recovery.
        let t2 = t1 + Duration::from_secs(10);
        monitor.note_picture(t2, (50, 100, 0));
        assert_eq!(monitor.poll(t2, true, 0, (50, 110, 0)), None);
        assert_eq!(
            monitor.poll(t2 + Duration::from_millis(1500), true, 0, (50, 160, 1)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t2 + Duration::from_secs(4), true, 0, (50, 210, 1)),
            Some(StallAction::ResetPipeline)
        );
        assert_eq!(
            monitor.poll(t2 + Duration::from_secs(10), true, 0, (50, 310, 1)),
            Some(StallAction::ReconnectWatch)
        );

        // When Discord marks the stream as paused, no false reconnect occurs even with traffic.
        let t3 = t2 + Duration::from_secs(20);
        monitor.set_paused(true, (50, 310, 0));
        assert_eq!(
            monitor.poll(t3 + Duration::from_secs(15), true, 3, (80, 500, 5)),
            None
        );
        // Unpausing starts with a fresh baseline and requires a full video stall before Stage 1.
        monitor.set_paused(false, (80, 500, 5));
        assert_eq!(
            monitor.poll(t3 + Duration::from_secs(16), true, 0, (85, 510, 5)),
            None
        );
        assert_eq!(
            monitor.poll(
                t3 + Duration::from_secs(16) + Duration::from_millis(450),
                true,
                0,
                (90, 520, 5)
            ),
            Some(StallAction::RequestKeyframe)
        );

        // Audio during a static screen must not age the timer for a new video stall.
        let t4 = t3 + Duration::from_secs(30);
        monitor.note_picture(t4, (90, 520, 5));
        assert_eq!(monitor.poll(t4, true, 0, (90, 530, 5)), None);
        assert_eq!(
            monitor.poll(t4 + Duration::from_millis(1500), true, 0, (90, 580, 5)),
            Some(StallAction::RequestKeyframe)
        );
        assert_eq!(
            monitor.poll(t4 + Duration::from_secs(4), true, 0, (91, 610, 5)),
            None
        );
        assert_eq!(
            monitor.poll(
                t4 + Duration::from_secs(4) + Duration::from_millis(450),
                true,
                0,
                (95, 660, 6)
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
}
