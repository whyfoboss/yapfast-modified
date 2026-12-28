//! Plays a video file in the stream worker ([`crate::stream_worker::Job::Play`]),
//! so FFmpeg reads files people sent outside Yapfast's window, and its memory
//! goes when playing stops. The file may still be downloading, in any order
//! ([`crate::playback`]): a read waits for the bytes it needs, and reports
//! where it waits, so the download can go there.
//!
//! Three threads share one [`State`]: the decoder fills queues of pictures
//! and sound, a few hundred milliseconds ahead; the sound thread plays the
//! sound on PulseAudio, matched to the clock; and the job's own thread shows
//! each picture when the clock reaches it, takes Yapfast's controls and reports
//! back. The clock is the system's, held while there's nothing to play, as
//! when the download falls behind.

use std::{
    collections::VecDeque,
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
        mpsc as channel,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};

use crate::{
    audio_io::Output,
    frames::Writer,
    stream_worker::{Control, PLAY_HEIGHT, PLAY_WIDTH, Report},
    video::{Next, Source, Video, fit},
};

/// What the sound plays at: 48 kHz stereo, as Yapfast's other sound does.
const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// How far ahead the decoder fills its queues.
const QUEUED_PICTURES: usize = 8;
const QUEUED_SOUND_MS: u64 = 2_000;
/// How far ahead the decoder keeps sound while the pictures' queue is full.
const SOUND_AHEAD_MS: u64 = 500;
/// How far sound may stray from the clock before it's skipped or waited for.
const SOUND_SLACK_MS: u64 = 80;

/// A file Yapfast is still downloading, perhaps out of order: reading reads
/// only the bytes Yapfast said arrived, and waits for the rest.
struct Download {
    file: File,
    /// Where the next read starts, as the file's own position is.
    at: u64,
    progress: Arc<Progress>,
    /// Set when a read should give up: Yapfast stops or moves elsewhere.
    interrupt: Arc<AtomicBool>,
}

/// Which bytes of a file are there: sorted, separate, half-open ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds the bytes from `from` up to `to`, joining the ranges they touch.
    pub(crate) fn add(&mut self, from: u64, to: u64) {
        if from >= to {
            return;
        }
        // The first range that ends at or after `from`, and the first that
        // starts after `to`: those between join the new one.
        let first = self.0.partition_point(|&(_, end)| end < from);
        let last = self.0.partition_point(|&(start, _)| start <= to);
        let joined = self.0[first..last]
            .iter()
            .fold((from, to), |(from, to), &(start, end)| {
                (from.min(start), to.max(end))
            });
        self.0.splice(first..last, [joined]);
    }

    /// How many bytes from `at` are there in a row.
    pub(crate) fn run(&self, at: u64) -> u64 {
        let index = self.0.partition_point(|&(_, end)| end <= at);
        match self.0.get(index) {
            Some(&(start, end)) if start <= at => end - at,
            _ => 0,
        }
    }

    /// The first byte from `at` that isn't there, and the next one that is
    /// after it, if any.
    pub(crate) fn gap(&self, at: u64) -> (u64, Option<u64>) {
        let from = at + self.run(at);
        let next = self.0.partition_point(|&(start, _)| start <= from);
        (from, self.0.get(next).map(|&(start, _)| start))
    }
}

/// How a download is going, which Yapfast tells the worker.
#[derive(Default)]
pub struct Progress {
    state: Mutex<Arrival>,
    arrived: Condvar,
}

#[derive(Default)]
struct Arrival {
    ranges: Ranges,
    /// The file's size, once known.
    size: Option<u64>,
    failed: bool,
    /// The byte a read waits for, and the one last reported, so each wait
    /// is reported once.
    needed: Option<u64>,
    reported: Option<u64>,
}

impl Progress {
    fn new(size: Option<u64>) -> Self {
        Self {
            state: Mutex::new(Arrival {
                size,
                ..Arrival::default()
            }),
            arrived: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Arrival> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn arrived(&self, from: u64, to: u64, size: Option<u64>) {
        let mut state = self.lock();
        state.ranges.add(from, to);
        state.size = state.size.or(size);
        self.arrived.notify_all();
    }

    fn downloaded(&self, size: u64) {
        self.arrived(0, size, Some(size));
    }

    fn failed(&self) {
        self.lock().failed = true;
        self.arrived.notify_all();
    }

    /// The byte a read waits for, once for each wait.
    fn needed(&self) -> Option<u64> {
        let mut state = self.lock();
        let needed = state.needed.filter(|at| state.reported != Some(*at))?;
        state.reported = Some(needed);
        Some(needed)
    }
}

impl Read for Download {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut state = self.progress.lock();
        loop {
            let run = state.ranges.run(self.at);
            if run > 0 {
                // A wait that's over is reported again when it comes back.
                state.needed = None;
                state.reported = None;
                drop(state);
                let wanted = buffer.len().min(usize::try_from(run).unwrap_or(usize::MAX));
                let read = self.file.read(&mut buffer[..wanted])?;
                self.at += read as u64;
                return Ok(read);
            }
            if state.size.is_some_and(|size| self.at >= size) {
                return Ok(0);
            }
            if state.failed {
                return Err(std::io::Error::other("the download failed"));
            }
            if self.interrupt.load(Ordering::Acquire) {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            state.needed = Some(self.at);
            state = self
                .progress
                .arrived
                .wait_timeout(state, Duration::from_millis(20))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

impl Seek for Download {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let to = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => self
                .size()
                .ok_or(std::io::ErrorKind::Unsupported)?
                .checked_add_signed(by),
        }
        .ok_or(std::io::ErrorKind::InvalidInput)?;
        self.at = self.file.seek(SeekFrom::Start(to))?;
        Ok(self.at)
    }
}

impl Source for Download {
    fn size(&mut self) -> Option<u64> {
        self.progress.lock().size
    }
}

/// The time in the video, which runs while it plays.
#[derive(Clone, Copy)]
struct Clock {
    at_ms: u64,
    since: Option<Instant>,
}

impl Clock {
    fn now(&self) -> u64 {
        self.at_ms
            + self
                .since
                .map_or(0, |since| since.elapsed().as_millis() as u64)
    }

    fn run(&mut self, running: bool) {
        if running != self.since.is_some() {
            self.at_ms = self.now();
            self.since = running.then(Instant::now);
        }
    }

    fn set(&mut self, at_ms: u64) {
        self.at_ms = at_ms;
        if self.since.is_some() {
            self.since = Some(Instant::now());
        }
    }
}

struct Picture {
    time: u64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Sound at [`RATE`] in [`CHANNELS`], from `time`; `at` frames of it played.
struct Sound {
    time: u64,
    samples: Vec<f32>,
    at: usize,
}

impl Sound {
    /// When its next frame plays.
    fn next_time(&self) -> u64 {
        self.time + (self.at / CHANNELS) as u64 * 1000 / u64::from(RATE)
    }

    fn frames_left(&self) -> usize {
        (self.samples.len() - self.at) / CHANNELS
    }
}

/// What the file is, once the decoder opened it.
struct Opened {
    duration_ms: Option<u64>,
    width: u32,
    height: u32,
    sound: bool,
}

struct State {
    /// Bumped by each move, so what was queued before it goes.
    generation: u64,
    pictures: VecDeque<Picture>,
    /// Bounded pool of recycled RGBA frame buffers to avoid multi-megabyte
    /// heap allocation/zeroing on every decoded frame.
    free_rgba: Vec<Vec<u8>>,
    sound: VecDeque<Sound>,
    /// Frames of sound queued.
    sound_frames: usize,
    /// Set if audio output fails mid-playback on a video with sound so decoding
    /// continues silently instead of stalling on an undrained audio queue.
    sound_stopped: bool,
    /// The decoder reached the end of the file.
    ended: bool,
    /// A move the decoder hasn't made yet.
    seek: Option<u64>,
    /// After a move, the next picture shows even while paused.
    show_next: bool,
    /// The largest pictures are drawn (clamped to `PLAY_WIDTH x PLAY_HEIGHT`).
    size: (u32, u32),
    /// When the picture showing shows in the file.
    shown: Option<u64>,
    playing: bool,
    clock: Clock,
    volume: f32,
    stop: bool,
    opened: Option<Opened>,
    failed: Option<String>,
}

fn clamp_play_size(size: (u32, u32)) -> (u32, u32) {
    (size.0.min(PLAY_WIDTH), size.1.min(PLAY_HEIGHT))
}

fn recycle_rgba(pool: &mut Vec<Vec<u8>>, buf: Vec<u8>) {
    if !buf.is_empty() && pool.len() < QUEUED_PICTURES {
        pool.push(buf);
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    interrupt: Arc<AtomicBool>,
}

impl Shared {
    fn new(size: (u32, u32), volume: f32, interrupt: Arc<AtomicBool>) -> Self {
        Self {
            state: Mutex::new(State {
                generation: 0,
                pictures: VecDeque::new(),
                free_rgba: Vec::with_capacity(QUEUED_PICTURES),
                sound: VecDeque::new(),
                sound_frames: 0,
                sound_stopped: false,
                ended: false,
                seek: None,
                show_next: true,
                size: clamp_play_size(size),
                shown: None,
                playing: true,
                clock: Clock {
                    at_ms: 0,
                    since: None,
                },
                volume,
                stop: false,
                opened: None,
                failed: None,
            }),
            changed: Condvar::new(),
            interrupt,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What the job needs besides its file.
pub struct Playing {
    pub path: std::path::PathBuf,
    /// The file's size, when Yapfast knows it before it's downloaded.
    pub size: Option<u64>,
    /// Pictures are drawn to fit this.
    pub width: u32,
    pub height: u32,
    /// Whether to play its sound, on these speakers or the default ones.
    pub sound: bool,
    pub speakers: Option<String>,
    pub volume: f32,
}

/// Plays the video until Yapfast stops it, reporting what it does.
pub fn play(
    job: Playing,
    mut writer: Writer,
    controls: channel::Receiver<Control>,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    let progress = Arc::new(Progress::new(job.size));
    let interrupt = Arc::new(AtomicBool::new(false));
    let download = Download {
        file: File::open(&job.path).context("could not open the video")?,
        at: 0,
        progress: progress.clone(),
        interrupt: interrupt.clone(),
    };
    let shared = Arc::new(Shared::new((job.width, job.height), job.volume, interrupt));
    let audio_only = (job.width, job.height) == (0, 0);
    let speaker = job
        .sound
        .then(|| {
            // About 100 ms queued: enough to ride out a busy moment.
            Output::<f32>::open_or_default(
                job.speakers.as_deref(),
                "Video",
                RATE,
                CHANNELS as u16,
                Some(Duration::from_millis(100)),
            )
            .context("could not open the speakers")
            .inspect_err(|error| {
                tracing::warn!(error = format!("{error:#}"), "playing the video silently")
            })
            .ok()
        })
        .flatten();
    anyhow::ensure!(
        !audio_only || speaker.is_some(),
        "Could not open the speakers for this voice message."
    );
    let decoder = {
        let shared = shared.clone();
        let sound = speaker.is_some();
        std::thread::Builder::new()
            .name("yapfast-video-decoder".into())
            .spawn(move || decode(download, sound, audio_only, &shared))
            .context("could not start decoding the video")?
    };
    let speaker = match speaker {
        Some(output) => {
            let shared = shared.clone();
            Some(
                std::thread::Builder::new()
                    .name("yapfast-video-sound".into())
                    .spawn(move || play_sound(output, &shared, audio_only))
                    .context("could not start the video's sound")?,
            )
        }
        None => None,
    };
    let result = show(&shared, &mut writer, &controls, &progress, stop, report);
    {
        let mut state = shared.lock();
        state.stop = true;
        shared.interrupt.store(true, Ordering::Release);
    }
    shared.changed.notify_all();
    let _ = decoder.join();
    if let Some(speaker) = speaker {
        let _ = speaker.join();
    }
    result
}

/// The job's own thread: shows pictures as the clock reaches them and takes
/// Yapfast's controls, until it stops.
fn show(
    shared: &Shared,
    writer: &mut Writer,
    controls: &channel::Receiver<Control>,
    progress: &Progress,
    stop: &AtomicBool,
    report: &mut dyn FnMut(Report),
) -> Result<()> {
    let mut opened = false;
    let mut audio_clock = None;
    let mut audio_drained = None;
    let mut finished = false;
    while !stop.load(Ordering::Relaxed) {
        let wait = {
            let state = shared.lock();
            match state.pictures.front() {
                _ if !state.playing => Duration::from_millis(100),
                Some(picture) => Duration::from_millis(
                    picture.time.saturating_sub(state.clock.now()).clamp(1, 20),
                ),
                None => Duration::from_millis(10),
            }
        };
        match controls.recv_timeout(wait) {
            Ok(control) => {
                finished &= !matches!(control, Control::Seek(_) | Control::Play);
                if matches!(control, Control::Seek(_) | Control::Pause) {
                    audio_drained = None;
                }
                take(shared, progress, control);
            }
            Err(channel::RecvTimeoutError::Timeout) => {}
            Err(channel::RecvTimeoutError::Disconnected) => break,
        }
        let mut state = shared.lock();
        if let Some(error) = state.failed.take() {
            anyhow::bail!(error);
        }
        if let Some(at) = progress.needed() {
            report(Report::Needs { at });
        }
        if !opened && let Some(file) = &state.opened {
            opened = true;
            report(Report::Opened {
                duration_ms: file.duration_ms,
                width: file.width,
                height: file.height,
                sound: file.sound,
            });
        }
        // The clock waits while there's nothing to play.
        let now = state.clock.now();
        if state.opened.as_ref().is_some_and(|file| file.width == 0)
            && audio_clock != Some(now / 200)
        {
            audio_clock = Some(now / 200);
            if let Err(error) = writer.write_timed(2, 2, now, |pixels| pixels.fill(0)) {
                tracing::warn!(%error, "could not publish audio-only video timestamp frame");
            }
        }
        let waiting = state.pictures.is_empty()
            && !state.ended
            && !state.sound.iter().any(|sound| sound.next_time() >= now);
        let running = state.playing && !waiting;
        state.clock.run(running);
        let now = state.clock.now();
        let mut shown = false;
        while let Some(picture) = state.pictures.front() {
            let due = state.show_next || (state.playing && picture.time <= now);
            if !due {
                break;
            }
            // A picture whose successor is due too came too late to show.
            let late =
                !state.show_next && state.pictures.get(1).is_some_and(|next| next.time <= now);
            let picture = state.pictures.pop_front().expect("a picture");
            shown = true;
            if !late && writer.fits(picture.width, picture.height) {
                state.show_next = false;
                state.shown = Some(picture.time);
                if let Err(error) =
                    writer.write_timed(picture.width, picture.height, picture.time, |pixels| {
                        pixels.copy_from_slice(&picture.rgba);
                    })
                {
                    tracing::warn!(%error, "could not publish decoded video player frame");
                }
            }
            recycle_rgba(&mut state.free_rgba, picture.rgba);
        }
        if shown {
            shared.changed.notify_all();
        }
        if state.ended && state.pictures.is_empty() && state.sound.is_empty() && state.playing {
            if audio_clock.is_some()
                && audio_drained.get_or_insert_with(Instant::now).elapsed()
                    < Duration::from_millis(100)
            {
                continue;
            }
            state.playing = false;
            state.clock.run(false);
            shared.changed.notify_all();
            if !finished {
                finished = true;
                report(Report::Finished);
            }
        }
    }
    Ok(())
}

/// Applies one of Yapfast's controls.
fn take(shared: &Shared, progress: &Progress, control: Control) {
    let mut state = shared.lock();
    match control {
        Control::Play => {
            if state.ended && state.pictures.is_empty() && state.sound.is_empty() {
                move_to(shared, &mut state, 0);
            }
            state.playing = true;
        }
        Control::Pause => {
            state.playing = false;
            state.clock.run(false);
        }
        Control::Seek(time_ms) => move_to(shared, &mut state, time_ms),
        Control::Volume(volume) => state.volume = volume,
        Control::Size { width, height } => {
            let clamped = clamp_play_size((width, height));
            if state.size != clamped {
                state.size = clamped;
                state.free_rgba.clear();
                // A still picture is drawn again at the new size. Playing,
                // the next pictures come at it: moving back to the one
                // showing would decode again from the keyframe before it on
                // each change, holding the video while the window resizes.
                if let Some(shown) = state.shown.filter(|_| !state.playing || state.ended) {
                    move_to(shared, &mut state, shown);
                }
            }
        }
        Control::Arrived { from, to, size } => progress.arrived(from, to, size),
        Control::Downloaded { size } => match size {
            Some(size) => progress.downloaded(size),
            None => progress.failed(),
        },
        Control::Send(_)
        | Control::Network(_)
        | Control::Switch(_)
        | Control::Hear(_)
        | Control::IncludeAudioPid(_)
        | Control::StreamPaused(_)
        | Control::HidePreview(_)
        | Control::Conversation { .. }
        | Control::Effects(_)
        | Control::ReplaySound(_)
        | Control::ReplayEnabled(_)
        | Control::SaveClip { .. } => {}
    }
    shared.changed.notify_all();
}

/// Moves to `time_ms`: what's queued goes, and the decoder starts again from
/// the keyframe before it.
fn move_to(shared: &Shared, state: &mut State, time_ms: u64) {
    state.generation += 1;
    state.seek = Some(time_ms);
    while let Some(picture) = state.pictures.pop_front() {
        recycle_rgba(&mut state.free_rgba, picture.rgba);
    }
    state.sound.clear();
    state.sound_frames = 0;
    state.ended = false;
    state.show_next = true;
    state.clock.set(time_ms);
    shared.interrupt.store(true, Ordering::Release);
}

/// The decoder's thread: opens the file, then keeps the queues filled.
fn decode(download: Download, sound: bool, audio_only: bool, shared: &Shared) {
    let opened = if audio_only {
        Video::open_sound(download)
    } else {
        Video::open(download, sound)
    };
    let Some(mut video) = opened else {
        let mut state = shared.lock();
        if !state.stop {
            state.failed = Some(
                if audio_only {
                    "Yapfast can't play this voice message."
                } else {
                    "Yapfast can't play this video."
                }
                .into(),
            );
        }
        return;
    };
    let mut resampler = video
        .sound
        .map(|(rate, channels)| Resampler::new(rate, channels));
    shared.lock().opened = Some(Opened {
        duration_ms: video.duration_ms,
        width: video.width,
        height: video.height,
        sound: resampler.is_some(),
    });
    // Pictures and sound before a move's time are decoded, not shown.
    let mut skip_until = 0;
    let mut last_picture = 0;
    // Since the last move, the last picture skipped, and whether one came
    // to show.
    let mut skipped = None;
    let mut queued = false;
    // Reading on to sound held back all the pictures it may; it goes on
    // once some are taken.
    let mut held = false;
    loop {
        let (generation, size, sound_only) = {
            let mut state = shared.lock();
            let sound_only = loop {
                if state.stop {
                    return;
                }
                if let Some(time_ms) = state.seek.take() {
                    // Clear interrupt while still holding the lock so a concurrent
                    // stop or newer seek cannot have its interrupt clobbered.
                    shared.interrupt.store(false, Ordering::Release);
                    drop(state);
                    if let Err(error) = video.seek(time_ms) {
                        tracing::debug!(
                            error = format!("{error:#}"),
                            "could not move in the video"
                        );
                    }
                    if let Some(resampler) = resampler.as_mut() {
                        resampler.reset();
                    }
                    skip_until = time_ms;
                    skipped = None;
                    queued = false;
                    held = false;
                    state = shared.lock();
                    continue;
                }
                let sound_ms = state.sound_frames as u64 * 1000 / u64::from(RATE);
                if !state.ended && (state.sound_stopped || sound_ms < QUEUED_SOUND_MS) {
                    if state.pictures.len() < QUEUED_PICTURES {
                        break false;
                    }
                    // Sound trails its pictures in the file: read on to it.
                    if resampler.is_some()
                        && !state.sound_stopped
                        && !held
                        && sound_ms < SOUND_AHEAD_MS
                    {
                        break true;
                    }
                }
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            };
            (state.generation, state.size, sound_only)
        };
        let next = if audio_only {
            video
                .decode_sound()
                .map(|sound| sound.map_or(Next::End, Next::Sound))
        } else if sound_only {
            match video.decode_sound() {
                Ok(Some(time)) => Ok(Next::Sound(time)),
                Ok(None) => {
                    held = true;
                    continue;
                }
                Err(error) => Err(error),
            }
        } else {
            held = false;
            video.decode()
        };
        let mut state = shared.lock();
        if state.generation != generation || state.seek.is_some() {
            continue;
        }
        match next {
            Ok(Next::Picture(time)) => {
                let time = time.unwrap_or(last_picture + 40);
                last_picture = time;
                if time < skip_until {
                    skipped = Some(time);
                    continue;
                }
                queued = true;
                let mut rgba = state.free_rgba.pop().unwrap_or_default();
                drop(state);
                let clamped = clamp_play_size(size);
                let (width, height) = fit(video.width, video.height, clamped.0, clamped.1);
                let needed = width as usize * height as usize * 4;
                if rgba.len() != needed {
                    rgba.resize(needed, 0);
                    if rgba.capacity() > needed.saturating_mul(2) {
                        rgba.shrink_to_fit();
                    }
                }
                if let Err(error) = video.picture(&mut rgba, width, height) {
                    tracing::debug!(
                        error = format!("{error:#}"),
                        "could not draw a video picture"
                    );
                    recycle_rgba(&mut shared.lock().free_rgba, rgba);
                    continue;
                }
                let mut state = shared.lock();
                if state.generation == generation {
                    state.pictures.push_back(Picture {
                        time,
                        width,
                        height,
                        rgba,
                    });
                } else {
                    recycle_rgba(&mut state.free_rgba, rgba);
                }
            }
            Ok(Next::Sound(time)) => {
                if state.sound_stopped {
                    continue;
                }
                let Some(resampler) = resampler.as_mut() else {
                    continue;
                };
                let sound = video.sound();
                resampler.follow(sound.rate, sound.channels);
                let samples = resampler.run(sound.samples);
                let time = time.unwrap_or_else(|| {
                    state.sound.back().map_or(skip_until, |sound| {
                        sound.time
                            + sound.samples.len() as u64 / CHANNELS as u64 * 1000 / u64::from(RATE)
                    })
                });
                let length = samples.len() / CHANNELS;
                if time + length as u64 * 1000 / u64::from(RATE) <= skip_until {
                    continue;
                }
                state.sound_frames += length;
                state.sound.push_back(Sound {
                    time,
                    samples,
                    at: 0,
                });
            }
            // A move past the last picture shows the last one.
            Ok(Next::End) if !queued && skipped.is_some() => state.seek = skipped.take(),
            Ok(Next::End) => state.ended = true,
            // A read a move or stop interrupted; the loop takes the move.
            Err(_) if shared.interrupt.load(Ordering::Acquire) => {}
            Err(error) => {
                tracing::debug!(error = format!("{error:#}"), "the video stopped decoding");
                if audio_only {
                    state.failed = Some("Yapfast couldn't decode this voice message.".into());
                }
                state.ended = true;
            }
        }
    }
}

/// The sound thread: plays queued sound when the clock reaches it.
fn play_sound(mut output: Output<f32>, shared: &Shared, audio_only: bool) {
    // 10 ms at a time.
    let frames = RATE as usize / 100;
    let mut generation = None;
    let mut flushed = true;
    let mut chunk = Vec::with_capacity(frames * CHANNELS);
    loop {
        let latency = output.latency().as_millis() as u64;
        let mut state = shared.lock();
        if state.stop {
            return;
        }
        if !state.playing || state.clock.since.is_none() || generation != Some(state.generation) {
            generation = Some(state.generation);
            if !flushed {
                drop(state);
                output.flush();
                flushed = true;
                continue;
            }
            if !state.playing || state.clock.since.is_none() {
                let _ = shared
                    .changed
                    .wait_timeout(state, Duration::from_millis(100));
                continue;
            }
        }
        flushed = false;
        // What's written now is heard after the speakers' latency.
        let target = state.clock.now() + latency;
        chunk.clear();
        while chunk.len() < frames * CHANNELS {
            let wanted = frames - chunk.len() / CHANNELS;
            let Some(sound) = state.sound.front_mut() else {
                break;
            };
            let time = sound.next_time();
            if time + SOUND_SLACK_MS < target {
                // Behind the clock: skip to it.
                let behind = ((target - time) * u64::from(RATE) / 1000) as usize;
                let skipped = behind.min(sound.frames_left());
                sound.at += skipped * CHANNELS;
                state.sound_frames -= skipped;
            } else if time > target + SOUND_SLACK_MS {
                // Ahead of it: silence until it's due.
                let early = ((time - target) * u64::from(RATE) / 1000) as usize;
                chunk.resize(chunk.len() + early.min(wanted) * CHANNELS, 0.0);
                break;
            } else {
                let taken = wanted.min(sound.frames_left());
                chunk.extend_from_slice(&sound.samples[sound.at..sound.at + taken * CHANNELS]);
                sound.at += taken * CHANNELS;
                state.sound_frames -= taken;
            }
            if state
                .sound
                .front()
                .is_some_and(|sound| sound.frames_left() == 0)
            {
                state.sound.pop_front();
            }
        }
        // Nothing to play keeps the speakers fed, so their latency holds.
        chunk.resize(frames * CHANNELS, 0.0);
        let volume = state.volume;
        drop(state);
        shared.changed.notify_all();
        if volume != 1.0 {
            for sample in &mut chunk {
                *sample *= volume;
            }
        }
        if let Err(error) = output.write(&chunk) {
            tracing::warn!(
                error = format!("{error:#}"),
                "stopped playing the video's sound"
            );
            let mut state = shared.lock();
            if audio_only {
                state.failed = Some("The voice message's audio output stopped.".into());
            } else {
                state.sound_stopped = true;
                state.sound.clear();
                state.sound_frames = 0;
            }
            drop(state);
            shared.changed.notify_all();
            return;
        }
    }
}

/// Turns sound of any rate and channels into [`RATE`] stereo, by linear
/// interpolation.
pub(crate) struct Resampler {
    channels: usize,
    /// Input frames for each output frame.
    step: f64,
    /// Where the next output frame falls, in input frames after `last`.
    position: f64,
    /// The previous input's last frame, or none at the start.
    last: Option<[f32; 2]>,
}

impl Resampler {
    pub(crate) fn new(rate: u32, channels: usize) -> Self {
        Self {
            channels,
            step: f64::from(rate) / f64::from(RATE),
            position: 0.0,
            last: None,
        }
    }

    fn reset(&mut self) {
        self.position = 0.0;
        self.last = None;
    }

    /// Takes sound at `rate` with `channels` from now on, as a file's
    /// decoder can change them partway.
    pub(crate) fn follow(&mut self, rate: u32, channels: usize) {
        if rate > 0 {
            self.step = f64::from(rate) / f64::from(RATE);
        }
        if channels > 0 {
            self.channels = channels;
        }
    }

    pub(crate) fn run(&mut self, input: &[f32]) -> Vec<f32> {
        let frames: Vec<[f32; 2]> = input
            .chunks_exact(self.channels.max(1))
            .map(stereo)
            .collect();
        let Some(&end) = frames.last() else {
            return Vec::new();
        };
        if self.step == 1.0 {
            return frames.into_iter().flatten().collect();
        }
        // At the start, the first frame stands in for the one before it.
        if self.last.is_none() {
            self.position = 1.0;
        }
        let first = *self.last.get_or_insert(frames[0]);
        let at = |index: usize| if index == 0 { first } else { frames[index - 1] };
        let mut output = Vec::with_capacity((frames.len() as f64 / self.step) as usize * 2 + 4);
        while self.position < frames.len() as f64 {
            let index = self.position as usize;
            let fraction = (self.position - index as f64) as f32;
            let (from, to) = (at(index), at(index + 1));
            output.push(from[0] + (to[0] - from[0]) * fraction);
            output.push(from[1] + (to[1] - from[1]) * fraction);
            self.position += self.step;
        }
        self.position -= frames.len() as f64;
        self.last = Some(end);
        output
    }
}

/// One frame of any channels as stereo: surround's centre goes to both sides.
fn stereo(frame: &[f32]) -> [f32; 2] {
    match frame {
        [mono] => [*mono, *mono],
        [left, right] => [*left, *right],
        [left, right, centre, rest @ ..] => {
            let (back_left, back_right) = match rest {
                [_, back_left, back_right, ..] => (*back_left, *back_right),
                _ => (0.0, 0.0),
            };
            [
                (left + 0.7 * centre + 0.7 * back_left) * 0.6,
                (right + 0.7 * centre + 0.7 * back_right) * 0.6,
            ]
        }
        [] => [0.0, 0.0],
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn resamples_to_48_khz_stereo() {
        let mut resampler = Resampler::new(24_000, 1);
        let first = resampler.run(&[0.0, 1.0, 0.0, -1.0]);
        let second = resampler.run(&[0.0, 1.0]);
        // Twice the frames, but for the last's, each on both sides,
        // continuing across calls.
        assert_eq!((first.len() + second.len()) / 2, 10);
        let left: Vec<f32> = first.iter().chain(&second).step_by(2).copied().collect();
        assert_eq!(left, [0.0, 0.5, 1.0, 0.5, 0.0, -0.5, -1.0, -0.5, 0.0, 0.5]);
        assert_eq!(
            first.iter().step_by(2).collect::<Vec<_>>(),
            first.iter().skip(1).step_by(2).collect::<Vec<_>>()
        );
        let same = Resampler::new(48_000, 2).run(&[0.1, 0.2, 0.3, 0.4]);
        assert_eq!(same, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn surround_folds_into_stereo() {
        assert_eq!(stereo(&[0.5]), [0.5, 0.5]);
        assert_eq!(stereo(&[0.1, 0.2]), [0.1, 0.2]);
        let [left, right] = stereo(&[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert!(left > 0.0 && right == 0.0);
    }

    #[test]
    fn the_clock_holds_while_paused() {
        let mut clock = Clock {
            at_ms: 0,
            since: None,
        };
        assert_eq!(clock.now(), 0);
        clock.run(true);
        std::thread::sleep(Duration::from_millis(30));
        clock.run(false);
        let paused = clock.now();
        assert!(paused >= 30);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(clock.now(), paused);
        clock.set(5_000);
        assert_eq!(clock.now(), 5_000);
    }

    /// Plays a fixture as the worker does, the file arriving after a moment.
    #[test]
    fn plays_a_video_as_it_downloads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("video.mp4");
        let video = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testing/fixtures/video-aac.mp4"),
        )
        .unwrap();
        std::fs::write(&path, &video[..video.len() / 2]).unwrap();
        let frames = crate::frames::Frames::create(160, 90).unwrap();
        let writer = Writer::open(&frames.path().unwrap()).unwrap();
        let (controls, received) = channel::channel();
        controls
            .send(Control::Arrived {
                from: 0,
                to: video.len() as u64 / 2,
                size: None,
            })
            .unwrap();
        let (reports, reported) = channel::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let job = Playing {
            path: path.clone(),
            size: Some(video.len() as u64),
            width: 80,
            height: 80,
            sound: false,
            speakers: None,
            volume: 1.0,
        };
        let player = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                play(job, writer, received, &stop, &mut |report| {
                    let _ = reports.send(report);
                })
            })
        };
        let report = || reported.recv_timeout(Duration::from_secs(5)).unwrap();
        // Pictures after the first half wait for the rest of the file.
        let started = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(&path, &video).unwrap();
        controls
            .send(Control::Downloaded {
                size: Some(video.len() as u64),
            })
            .unwrap();
        assert!(matches!(
            report(),
            Report::Opened {
                width: 160,
                height: 90,
                duration_ms: Some(1900..=2100),
                ..
            }
        ));
        let mut times = vec![];
        while !matches!(reported.try_recv(), Ok(Report::Finished)) {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "it plays to the end"
            );
            if let Some(((width, height), time)) =
                frames.take_timed(|width, height, _| (width, height))
            {
                assert_eq!((width, height), (80, 45), "fit to the size asked for");
                times.push(time);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // The last picture comes with the end.
        times.extend(frames.take_timed(|_, _, _| ()).map(|(_, time)| time));
        // About two seconds, in order, mostly every picture.
        assert!(
            started.elapsed() >= Duration::from_millis(1900),
            "{:?}",
            started.elapsed()
        );
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        assert!(
            times.len() > 25 && *times.last().unwrap() >= 1900,
            "{times:?}"
        );

        // Moving while it waits at the end shows the picture there; playing
        // goes on from it.
        controls.send(Control::Seek(1000)).unwrap();
        let shown = || {
            let waiting = Instant::now();
            loop {
                if let Some((_, time)) = frames.take_timed(|_, _, _| ()) {
                    return time;
                }
                assert!(
                    waiting.elapsed() < Duration::from_secs(5),
                    "a picture shows"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(shown(), 1000);
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            frames.take_timed(|_, _, _| ()).is_none(),
            "paused at the end"
        );
        controls.send(Control::Play).unwrap();
        let mut last = shown();
        assert!(last > 1000);
        // Resizing while it plays, as while dragging the window's edge,
        // doesn't hold it back: pictures go on at the new size.
        let mut times = vec![last];
        for step in 0..20 {
            controls
                .send(Control::Size {
                    width: 80 + step % 2 * 20,
                    height: 80,
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(10));
            times.extend(frames.take_timed(|_, _, _| ()).map(|(_, time)| time));
        }
        assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        assert!(*times.last().unwrap() >= last + 100, "{times:?}");
        last = *times.last().unwrap();
        controls.send(Control::Pause).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        if let Some((_, time)) = frames.take_timed(|_, _, _| ()) {
            last = time;
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(frames.take_timed(|_, _, _| ()).is_none(), "paused");

        // Larger, as in the viewer: the picture showing is drawn again at
        // the new size, and it stays paused.
        controls
            .send(Control::Size {
                width: 160,
                height: 160,
            })
            .unwrap();
        let redrawn = loop {
            if let Some(redrawn) = frames.take_timed(|width, height, _| (width, height)) {
                break redrawn;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(redrawn, ((160, 90), last));
        std::thread::sleep(Duration::from_millis(200));
        assert!(frames.take_timed(|_, _, _| ()).is_none(), "still paused");
        // Moving past the last picture shows the last one.
        controls.send(Control::Seek(60_000)).unwrap();
        assert!(shown() >= 1900);
        stop.store(true, Ordering::Relaxed);
        player.join().unwrap().unwrap();
    }

    /// In a file, sound trails the pictures it plays with, by up to a
    /// second. With pictures queued and none shown yet, the decoder still
    /// reads on to the sound that plays with them.
    #[test]
    fn sound_keeps_ahead_while_pictures_wait() {
        // As a phone or a fragmented MP4 has it: a second of pictures, then
        // the second's sound.
        for name in ["video-fragmented.mp4", "video-aac.mp4", "video-opus.webm"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testing/fixtures")
                .join(name);
            let progress = Arc::new(Progress::new(None));
            progress.downloaded(std::fs::metadata(&path).unwrap().len());
            let interrupt = Arc::new(AtomicBool::new(false));
            let download = Download {
                file: File::open(&path).unwrap(),
                at: 0,
                progress,
                interrupt: interrupt.clone(),
            };
            let shared = Arc::new(Shared::new((80, 80), 1.0, interrupt));
            let decoder = {
                let shared = shared.clone();
                std::thread::spawn(move || decode(download, true, false, &shared))
            };
            let started = Instant::now();
            while shared.lock().pictures.len() < QUEUED_PICTURES {
                assert!(started.elapsed() < Duration::from_secs(5), "{name}");
                std::thread::sleep(Duration::from_millis(5));
            }
            // Until it rests.
            std::thread::sleep(Duration::from_millis(200));
            {
                let state = shared.lock();
                let sound_ms = state.sound_frames as u64 * 1000 / u64::from(RATE);
                assert!(sound_ms >= SOUND_AHEAD_MS, "{name}: {sound_ms} ms of sound");
                assert_eq!(state.pictures.len(), QUEUED_PICTURES, "{name}");
            }
            shared.lock().stop = true;
            shared.changed.notify_all();
            decoder.join().unwrap();
        }
    }

    #[test]
    fn ranges_join_and_tell_their_gaps() {
        let mut ranges = Ranges::default();
        ranges.add(10, 20);
        ranges.add(30, 40);
        assert_eq!((ranges.run(5), ranges.run(10), ranges.run(15)), (0, 10, 5));
        assert_eq!(ranges.run(20), 0);
        assert_eq!(ranges.gap(0), (0, Some(10)));
        assert_eq!(ranges.gap(12), (20, Some(30)));
        assert_eq!(ranges.gap(35), (40, None));
        ranges.add(20, 30);
        assert_eq!(ranges, Ranges(vec![(10, 40)]), "touching ranges join");
        ranges.add(0, 5);
        ranges.add(3, 50);
        assert_eq!(ranges, Ranges(vec![(0, 50)]));
        ranges.add(7, 7);
        assert_eq!(ranges, Ranges(vec![(0, 50)]), "nothing added");
    }

    #[test]
    fn reading_waits_for_the_download() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("video");
        // Bytes in the file count once Yapfast says they arrived: until
        // then, they may be a hole the download hasn't filled.
        std::fs::write(&path, b"abcdef").unwrap();
        let progress = Arc::new(Progress::new(None));
        progress.arrived(0, 3, None);
        let mut download = Download {
            file: File::open(&path).unwrap(),
            at: 0,
            progress: progress.clone(),
            interrupt: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(download.size(), None);
        let reader = std::thread::spawn(move || {
            let mut read = Vec::new();
            download.read_to_end(&mut read).unwrap();
            (read, download.size())
        });
        // It reports the byte it waits for, once.
        let started = Instant::now();
        let needed = loop {
            if let Some(needed) = progress.needed() {
                break needed;
            }
            assert!(started.elapsed() < Duration::from_secs(5), "it waits");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(needed, 3);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(progress.needed(), None, "reported once");
        progress.downloaded(6);
        let (read, size) = reader.join().unwrap();
        assert_eq!(read, b"abcdef");
        assert_eq!(size, Some(6));
    }

    /// An MP4 whose index comes last, as OBS and many recorders write them,
    /// opens from its last bytes, before the rest arrives: its read past
    /// the pictures reports the byte it needs.
    #[test]
    fn opens_from_an_index_at_the_end() {
        let video = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testing/fixtures/gif-av1.mp4"),
        )
        .unwrap();
        // Its boxes: ftyp, free, mdat, moov. A megabyte of `free` before the
        // moov stands for a long video's pictures, leaving their offsets as
        // they are.
        let mut at = 0;
        let mut moov = None;
        while at + 8 <= video.len() {
            let size = u32::from_be_bytes(video[at..at + 4].try_into().unwrap()) as usize;
            if &video[at + 4..at + 8] == b"moov" {
                moov = Some(at);
            }
            at += size;
        }
        let moov = moov.expect("an index at the end");
        let padding = 1 << 20;
        let mut file = video[..moov].to_vec();
        file.extend_from_slice(&(padding as u32 + 8).to_be_bytes());
        file.extend_from_slice(b"free");
        file.resize(file.len() + padding, 0);
        let index = file.len() as u64;
        file.extend_from_slice(&video[moov..]);
        let size = file.len() as u64;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("video.mp4");
        std::fs::write(&path, &file).unwrap();
        let frames = crate::frames::Frames::create(160, 90).unwrap();
        let writer = Writer::open(&frames.path().unwrap()).unwrap();
        let (controls, received) = channel::channel();
        let (reports, reported) = channel::channel();
        let stop = Arc::new(AtomicBool::new(false));
        // The start, as FFmpeg probes its first 2 KB, then the pictures.
        controls
            .send(Control::Arrived {
                from: 0,
                to: moov as u64 + 4096,
                size: Some(size),
            })
            .unwrap();
        let job = Playing {
            path,
            size: Some(size),
            width: 80,
            height: 80,
            sound: false,
            speakers: None,
            volume: 1.0,
        };
        let player = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                play(job, writer, received, &stop, &mut |report| {
                    let _ = reports.send(report);
                })
            })
        };
        let report = || reported.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(report(), Report::Needs { at: index });
        controls
            .send(Control::Arrived {
                from: index,
                to: size,
                size: Some(size),
            })
            .unwrap();
        assert!(matches!(report(), Report::Opened { .. }), "opened");
        let started = Instant::now();
        while frames.take_timed(|_, _, _| ()).is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "a picture shows"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        controls.send(Control::Pause).unwrap();
        controls.send(Control::Seek(300)).unwrap();
        let seeking = Instant::now();
        loop {
            if frames
                .take_timed(|_, _, _| ())
                .is_some_and(|(_, time)| time >= 250)
            {
                break;
            }
            assert!(
                seeking.elapsed() < Duration::from_secs(5),
                "seeks with the gap still missing"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
        player.join().unwrap().unwrap();
    }

    #[test]
    fn rgba_pool_is_bounded_and_size_clamps_to_play_bounds() {
        assert_eq!(clamp_play_size((3840, 2160)), (PLAY_WIDTH, PLAY_HEIGHT));
        assert_eq!(clamp_play_size((1920, 1080)), (1920, 1080));

        let mut pool = Vec::new();
        recycle_rgba(&mut pool, Vec::new());
        assert!(pool.is_empty(), "empty buffers are never pooled");
        for _ in 0..(QUEUED_PICTURES + 4) {
            recycle_rgba(&mut pool, vec![0u8; 64]);
        }
        assert_eq!(pool.len(), QUEUED_PICTURES);
    }

    #[test]
    fn move_to_recycles_queued_rgba_and_sets_release_interrupt() {
        let interrupt = Arc::new(AtomicBool::new(false));
        let shared = Shared::new((3840, 2160), 1.0, interrupt.clone());
        {
            let mut state = shared.lock();
            assert_eq!(state.size, (PLAY_WIDTH, PLAY_HEIGHT));
            state.pictures.push_back(Picture {
                time: 0,
                width: 4,
                height: 4,
                rgba: vec![1u8; 64],
            });
            move_to(&shared, &mut state, 500);
            assert!(state.pictures.is_empty());
            assert_eq!(state.free_rgba.len(), 1);
            assert_eq!(state.seek, Some(500));
        }
        assert!(interrupt.load(Ordering::Acquire));
    }
}
