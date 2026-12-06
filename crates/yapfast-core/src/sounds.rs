//! Yapfast's own short sounds for calls and messages: joining and leaving, mute and
//! deafen, a new message or mention, someone starting or stopping a stream,
//! and someone starting or stopping watching one. They come in six sets with one
//! character each, all in F major pentatonic so any two sound well together.
//! Four are synthesized as they play; two play the score on one recorded
//! note each, the only sound bundled.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

use crate::audio_io::{Output, RATE};
const TAU: f32 = std::f32::consts::TAU;

/// The instrument every sound plays on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundSet {
    /// A recorded kalimba's pluck.
    #[default]
    NewKalimba,
    /// A muffled piano.
    Felt,
    /// A low marimba under a soft mallet.
    Marimba,
    /// A mellow electric piano.
    Rhodes,
    /// Three sine waves a little apart, which shimmer.
    Glow,
    /// A recorded breathy wooden flute, shaped into a struck note.
    Flute,
    /// Synthesized Discord-style call, stream, and notification sounds.
    Discord,
}

impl SoundSet {
    /// In the order Settings lists them, which `layout.json` doesn't depend on.
    pub const ALL: [Self; 7] = [
        Self::NewKalimba,
        Self::Felt,
        Self::Marimba,
        Self::Rhodes,
        Self::Glow,
        Self::Flute,
        Self::Discord,
    ];

    /// Whether the set plays a recorded note rather than a synthesized one.
    fn recorded(self) -> bool {
        matches!(self, Self::NewKalimba | Self::Flute)
    }
}

/// One recorded note: 24 kHz mono 16-bit little-endian samples, made with
/// ElevenLabs' sound generator, and the note it plays at its own speed. The
/// score plays it faster or slower for each of its notes.
struct Sample {
    pcm: &'static [u8],
    root: f32,
}

/// The rate [`Sample`]s are stored at. Recorded sets are low-passed at
/// [`SAMPLED_CUTOFF`], so nothing above 12 kHz is needed.
const SAMPLE_RATE: f32 = 24_000.0;

/// G4, a few cents sharp.
static KALIMBA: Sample = Sample {
    pcm: include_bytes!("../sounds/kalimba.pcm"),
    root: 67.06,
};

/// Recorded near C6 and played two octaves up from the score, its own register:
/// from C4 the score sounds C6.
static FLUTE: Sample = Sample {
    pcm: include_bytes!("../sounds/flute.pcm"),
    root: 59.95,
};

impl Sample {
    /// The recording at `time` seconds played `speed` times as fast, between
    /// stored samples by a straight line, and silent past its end.
    fn at(&self, time: f32, speed: f32) -> f32 {
        let position = time * SAMPLE_RATE * speed;
        let index = position as usize;
        let read = |index: usize| {
            self.pcm.get(index * 2..index * 2 + 2).map_or(0.0, |bytes| {
                f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32768.0
            })
        };
        let between = position - index as f32;
        read(index) * (1.0 - between) + read(index + 1) * between
    }

    /// One note at `hz`, `time` seconds after it starts. A recording can't
    /// ring for less time, so `fade` below 1 fades it out sooner instead, as
    /// the synthesized sets shorten their notes.
    fn voice(&self, hz: f32, time: f32, fade: f32) -> f32 {
        let sooner = (1.0 / fade - 1.0) / 0.25;
        self.at(time, hz / frequency(self.root)) * (-time * sooner).exp() * attack(time, 0.002)
    }
}

/// What a sound announces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sound {
    /// Someone, this account included, joined the call this account is in.
    Join,
    /// Someone left that call, or this account did.
    Leave,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    /// A message that notifies.
    Message,
    /// A message that mentions this account.
    Mention,
    /// Someone else started watching this account's stream, or the one it
    /// watches.
    ViewerJoin,
    /// Someone else stopped watching it.
    ViewerLeave,
    /// Someone else in the call started streaming.
    StreamStart,
    /// Someone else stopped streaming, staying in the call.
    StreamStop,
    /// Local push-to-talk key pressed while in a call.
    PttOn,
    /// Local push-to-talk key released while in a call.
    PttOff,
}

impl Sound {
    pub const ALL: [Self; 14] = [
        Self::Join,
        Self::Leave,
        Self::Mute,
        Self::Unmute,
        Self::Deafen,
        Self::Undeafen,
        Self::Message,
        Self::Mention,
        Self::ViewerJoin,
        Self::ViewerLeave,
        Self::StreamStart,
        Self::StreamStop,
        Self::PttOn,
        Self::PttOff,
    ];
}

/// The MIDI notes the sounds use.
const F3: f32 = 53.0;
const C4: f32 = 60.0;
const F4: f32 = 65.0;
const A4: f32 = 69.0;
const C5: f32 = 72.0;
const F5: f32 = 77.0;

/// A sound's notes (start in seconds, MIDI note, velocity), how much faster
/// than usual they fade, and its loudness against the others in dB.
fn score(sound: Sound) -> (&'static [(f32, f32, f32)], f32, f32) {
    match sound {
        // Rising as someone arrives, falling as they go.
        Sound::Join => (&[(0.0, C4, 0.8), (0.14, F4, 1.0)], 1.0, 0.0),
        Sound::Leave => (&[(0.0, F4, 0.9), (0.16, C4, 0.75)], 1.0, -1.5),
        // Quick flicks, quieter, since they're heard most.
        Sound::Mute => (&[(0.0, A4, 0.8), (0.08, F4, 0.7)], 0.45, -4.0),
        Sound::Unmute => (&[(0.0, F4, 0.7), (0.08, A4, 0.8)], 0.45, -4.0),
        // Mute's flicks, lower.
        Sound::Deafen => (&[(0.0, C4, 0.8), (0.09, F3, 0.7)], 0.5, -3.0),
        Sound::Undeafen => (&[(0.0, F3, 0.7), (0.09, C4, 0.8)], 0.5, -3.0),
        Sound::Message => (&[(0.0, F4, 0.6), (0.0, A4, 0.8)], 0.8, -2.0),
        Sound::Mention => (
            &[(0.0, C4, 0.7), (0.09, F4, 0.8), (0.18, A4, 1.0)],
            0.9,
            0.0,
        ),
        // Join and Leave an octave up, quicker and quieter: a viewer comes
        // and goes more lightly than someone joining the call.
        Sound::ViewerJoin => (&[(0.0, C5, 0.7), (0.1, F5, 0.85)], 0.7, -4.0),
        Sound::ViewerLeave => (&[(0.0, F5, 0.75), (0.11, C5, 0.65)], 0.7, -5.0),
        // An open fifth, then the octave above it: something opening up.
        // Ending, the octave falls back to the fifth, quieter.
        Sound::StreamStart => (
            &[(0.0, F4, 0.7), (0.0, C5, 0.6), (0.12, F5, 0.85)],
            0.9,
            -2.0,
        ),
        Sound::StreamStop => (
            &[(0.0, F5, 0.75), (0.13, F4, 0.65), (0.13, C5, 0.55)],
            0.9,
            -3.5,
        ),
        // Subtle crisp PTT activate/deactivate ticks.
        Sound::PttOn => (&[(0.0, A4, 0.65)], 0.25, -7.0),
        Sound::PttOff => (&[(0.0, F4, 0.6)], 0.25, -7.5),
    }
}

fn frequency(midi: f32) -> f32 {
    440.0 * 2f32.powf((midi - 69.0) / 12.0)
}

/// A raised-cosine fade in over `seconds`, so notes don't click.
fn attack(time: f32, seconds: f32) -> f32 {
    if time < seconds {
        0.5 - 0.5 * (std::f32::consts::PI * time / seconds).cos()
    } else {
        1.0
    }
}

/// One note of `set` at `time` seconds after it starts. Lower notes ring a
/// little longer, as a real instrument's do; `fade` shortens them all.
fn voice(set: SoundSet, hz: f32, time: f32, velocity: f32, fade: f32) -> f32 {
    let sine = |ratio: f32| (TAU * hz * ratio * time).sin();
    let decay = |seconds: f32| (-time / seconds).exp();
    match set {
        SoundSet::Felt => {
            let longer = (440.0 / hz).powf(0.3);
            let partials = [
                (1.0, 1.0),
                (2.0, 0.35 * velocity),
                (3.0, 0.12 * velocity),
                (4.0, 0.05 * velocity),
            ];
            let sum: f32 = partials
                .iter()
                .map(|&(n, amplitude)| {
                    amplitude * sine(n) * decay(0.18 * longer * fade / n.powf(0.7))
                })
                .sum();
            sum * attack(time, 0.010) / 1.2
        }
        SoundSet::Marimba => {
            let longer = (440.0 / hz).powf(0.35);
            let tone = sine(1.0) * decay(0.16 * longer * fade)
                + 0.12 * velocity * sine(3.93) * decay(0.04 * longer * fade);
            tone * attack(time, 0.008)
        }
        SoundSet::Rhodes => {
            let longer = (440.0 / hz).powf(0.3);
            // Frequency modulation, brightest as the note is struck.
            let index = 0.15 + 0.6 * velocity * decay(0.1);
            (TAU * hz * time + index * sine(1.0)).sin()
                * decay(0.2 * longer * fade)
                * attack(time, 0.006)
        }
        SoundSet::NewKalimba => KALIMBA.voice(hz, time, fade),
        SoundSet::Flute => FLUTE.voice(hz, time, fade),
        SoundSet::Glow => {
            let longer = (440.0 / hz).powf(0.3);
            let tone = (sine(0.9975) + sine(1.0) + sine(1.0025)) / 3.0
                + 0.10 * velocity * sine(2.0) * decay(0.15);
            tone * decay(0.15 * longer * fade) * attack(time, 0.018)
        }
        // Rendered through `render_discord` with dedicated per-event envelopes.
        SoundSet::Discord => 0.0,
    }
}

/// One synthesized voice in the Discord-style sound set: onset, starting and
/// ending frequencies (Hz), glide time, exponential decay, amplitude, harmonic
/// color (2nd/3rd partial weights), and stereo pan (-1..=1).
struct DiscordNote {
    start: f32,
    hz_start: f32,
    hz_end: f32,
    glide: f32,
    decay: f32,
    gain: f32,
    second: f32,
    third: f32,
    pan: f32,
}

fn discord_notes(sound: Sound) -> &'static [DiscordNote] {
    macro_rules! n {
        ($start:expr, $f0:expr, $f1:expr, $glide:expr, $decay:expr, $gain:expr, $h2:expr, $h3:expr, $pan:expr) => {
            DiscordNote {
                start: $start,
                hz_start: $f0,
                hz_end: $f1,
                glide: $glide,
                decay: $decay,
                gain: $gain,
                second: $h2,
                third: $h3,
                pan: $pan,
            }
        };
    }
    match sound {
        // Rising two-tone arrival ("bwoop-BOP").
        Sound::Join => &[
            n!(0.000, 311.13, 338.0, 0.032, 0.068, 0.78, 0.20, 0.05, -0.06),
            n!(0.102, 466.16, 523.25, 0.026, 0.115, 1.00, 0.24, 0.08, 0.06),
        ],
        // Falling two-tone departure ("bop-bwoop").
        Sound::Leave => &[
            n!(0.000, 466.16, 440.0, 0.030, 0.072, 0.90, 0.18, 0.05, 0.06),
            n!(0.110, 329.63, 277.18, 0.042, 0.125, 0.82, 0.14, 0.03, -0.06),
        ],
        // Snappy descending double-click for mic mute.
        Sound::Mute => &[
            n!(0.000, 523.25, 440.0, 0.018, 0.034, 0.85, 0.22, 0.08, 0.0),
            n!(0.058, 349.23, 293.66, 0.022, 0.058, 0.80, 0.12, 0.03, 0.0),
        ],
        // Snappy rising double-click for mic unmute.
        Sound::Unmute => &[
            n!(0.000, 349.23, 392.0, 0.016, 0.034, 0.78, 0.18, 0.05, 0.0),
            n!(0.056, 523.25, 587.33, 0.022, 0.066, 0.92, 0.26, 0.09, 0.0),
        ],
        // Deeper, muffled descending double-thud for deafen.
        Sound::Deafen => &[
            n!(0.000, 329.63, 277.18, 0.024, 0.048, 0.88, 0.10, 0.02, -0.04),
            n!(0.072, 220.00, 185.00, 0.030, 0.085, 0.90, 0.08, 0.01, 0.04),
        ],
        // Opening rising double-tone with clear upper bloom for undeafen.
        Sound::Undeafen => &[
            n!(0.000, 246.94, 261.63, 0.020, 0.046, 0.76, 0.14, 0.03, -0.04),
            n!(0.068, 392.00, 440.00, 0.026, 0.095, 0.96, 0.28, 0.10, 0.04),
        ],
        // Iconic hollow bubble pop-pop for messages.
        Sound::Message => &[
            n!(0.000, 587.33, 880.00, 0.018, 0.048, 0.86, 0.16, 0.04, -0.05),
            n!(0.076, 987.77, 1174.66, 0.016, 0.072, 0.94, 0.14, 0.03, 0.05),
        ],
        // Fuller ascending 3-note bubble ping for mentions.
        Sound::Mention => &[
            n!(0.000, 659.25, 783.99, 0.016, 0.052, 0.78, 0.18, 0.04, -0.08),
            n!(0.066, 880.00, 987.77, 0.016, 0.062, 0.88, 0.20, 0.06, 0.0),
            n!(
                0.132, 1174.66, 1318.51, 0.018, 0.105, 1.00, 0.22, 0.07, 0.08
            ),
        ],
        // Light high rising blip when a viewer joins the stream.
        Sound::ViewerJoin => &[
            n!(0.000, 659.25, 739.99, 0.016, 0.045, 0.72, 0.14, 0.03, -0.05),
            n!(0.070, 987.77, 1046.50, 0.018, 0.076, 0.88, 0.18, 0.05, 0.05),
        ],
        // Light high falling blip when a viewer leaves the stream.
        Sound::ViewerLeave => &[
            n!(0.000, 880.00, 783.99, 0.018, 0.048, 0.78, 0.14, 0.03, 0.05),
            n!(0.076, 587.33, 523.25, 0.022, 0.082, 0.72, 0.12, 0.02, -0.05),
        ],
        // Uplifting 3-note Go Live start chime.
        Sound::StreamStart => &[
            n!(0.000, 440.00, 440.00, 0.010, 0.068, 0.72, 0.20, 0.06, -0.08),
            n!(0.062, 554.37, 554.37, 0.010, 0.078, 0.82, 0.22, 0.07, 0.0),
            n!(0.124, 659.25, 659.25, 0.010, 0.125, 0.96, 0.24, 0.08, 0.08),
            n!(0.124, 880.00, 880.00, 0.010, 0.095, 0.36, 0.10, 0.02, 0.08),
        ],
        // Gentle descending Go Live stop chime.
        Sound::StreamStop => &[
            n!(0.000, 783.99, 783.99, 0.010, 0.068, 0.82, 0.18, 0.05, 0.08),
            n!(0.068, 587.33, 587.33, 0.010, 0.080, 0.78, 0.16, 0.04, 0.0),
            n!(0.136, 440.00, 392.00, 0.030, 0.120, 0.80, 0.14, 0.03, -0.08),
        ],
        // Subtle Discord-style push-to-talk activate/deactivate blips.
        Sound::PttOn => &[n!(
            0.000, 466.16, 554.37, 0.012, 0.026, 0.68, 0.14, 0.03, 0.0
        )],
        Sound::PttOff => &[n!(
            0.000, 415.30, 349.23, 0.012, 0.028, 0.62, 0.12, 0.02, 0.0
        )],
    }
}

fn render_discord(sound: Sound) -> Vec<f32> {
    let notes = discord_notes(sound);
    let (_, _, loudness) = score(sound);
    let last_end = notes
        .iter()
        .fold(0.0f32, |acc, note| acc.max(note.start + note.decay * 6.5));
    let frames = ((last_end.max(0.32) + 0.08) * RATE as f32) as usize;
    let mut left = vec![0.0f32; frames];
    let mut right = vec![0.0f32; frames];
    let dt = 1.0 / RATE as f32;

    for note in notes {
        let first = (note.start * RATE as f32) as usize;
        let duration_frames = ((note.decay * 6.5) * RATE as f32) as usize;
        let end = (first + duration_frames).min(frames);
        let l_gain = note.gain * (1.0 - note.pan.max(0.0));
        let r_gain = note.gain * (1.0 + note.pan.min(0.0));
        let mut phase = 0.0f32;
        for (i, frame) in (first..end).enumerate() {
            let t = i as f32 * dt;
            let k = if note.glide > 0.0 {
                1.0 - (-t / note.glide).exp()
            } else {
                1.0
            };
            let hz = note.hz_start + (note.hz_end - note.hz_start) * k;
            phase += TAU * hz * dt;
            let env = attack(t, 0.003) * (-t / note.decay).exp();
            // Subtle damped upper harmonics give a crisp wooden/glass UI pop without harshness.
            let body = phase.sin()
                + note.second * (phase * 2.0).sin() * (-t / (note.decay * 0.45)).exp()
                + note.third * (phase * 3.0).sin() * (-t / (note.decay * 0.25)).exp();
            let sample = body * env;
            left[frame] += sample * l_gain;
            right[frame] += sample * r_gain;
        }
    }

    let cutoff = match sound {
        Sound::Deafen => 2200.0,
        Sound::Mute | Sound::Unmute => 5200.0,
        _ => 6500.0,
    };
    low_pass(&mut left, cutoff);
    low_pass(&mut right, cutoff);

    let mut stereo = Vec::with_capacity(frames * 2);
    for (l, r) in left.into_iter().zip(right) {
        stereo.push(l);
        stereo.push(r);
    }

    let peak = stereo
        .iter()
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    let min_frames = (0.22 * RATE as f32) as usize;
    let active_end = stereo
        .chunks(2)
        .rposition(|frame| frame.iter().any(|sample| sample.abs() > peak * 0.005))
        .map_or(min_frames, |frame| (frame + 1).max(min_frames))
        .min(frames);
    stereo.truncate(active_end * 2);
    let gain = if peak > 0.0 {
        PEAK * 10f32.powf(loudness / 20.0) / peak
    } else {
        0.0
    };
    let tail = active_end.min(RATE as usize / 40);
    for (frame, pair) in stereo.chunks_mut(2).enumerate() {
        let left_frames = active_end - frame;
        let fade = if left_frames <= tail {
            (left_frames as f32 / tail as f32).powi(2)
        } else {
            1.0
        };
        pair.iter_mut().for_each(|sample| *sample *= gain * fade);
    }
    stereo
}

/// A second-order Butterworth low-pass at `cutoff` Hz, in place.
fn low_pass(samples: &mut [f32], cutoff: f32) {
    let w = TAU * cutoff / RATE as f32;
    let alpha = w.sin() / std::f32::consts::SQRT_2;
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - w.cos()) / 2.0 / a0;
    let b1 = (1.0 - w.cos()) / a0;
    let a1 = -2.0 * w.cos() / a0;
    let a2 = (1.0 - alpha) / a0;
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    for sample in samples {
        let y = b0 * *sample + b1 * x1 + b0 * x2 - a1 * y1 - a2 * y2;
        (x2, x1, y2, y1) = (x1, *sample, y1, y);
        *sample = y;
    }
}

/// A small, dark room for each ear: 10 ms of quiet, then low-passed noise
/// fading by 60 dB in 0.3 s, at unit energy. The same every time.
fn room() -> [Vec<f32>; 2] {
    let mut seed: u32 = 7;
    let mut uniform = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        seed as f32 / 4_294_967_296.0
    };
    let silent = (0.010 * RATE as f32) as usize;
    let length = (0.4 * RATE as f32) as usize;
    std::array::from_fn(|_| {
        let mut response = vec![0.0f32; silent + length];
        for (index, sample) in response[silent..].iter_mut().enumerate() {
            let time = index as f32 / RATE as f32;
            let noise = (-2.0 * (1.0 - uniform()).ln()).sqrt() * (TAU * uniform()).cos();
            *sample = noise * (-6.9 * time / 0.3).exp();
        }
        low_pass(&mut response[silent..], 2000.0);
        let energy = response.iter().map(|sample| sample * sample).sum::<f32>();
        response
            .iter_mut()
            .for_each(|sample| *sample /= energy.sqrt());
        response
    })
}

/// Where recorded sets are low-passed: the synthesized ones' 3 kHz would take
/// the kalimba's ring and the flute's breath, so only the top goes.
const SAMPLED_CUTOFF: f32 = 9000.0;

/// How much of the room is heard against the sound itself.
const ROOM: f32 = 0.07;

/// The loudest sounds peak at a quarter of full scale, 12 dB under, so twice
/// the volume, the slider's 200%, reaches it.
const PEAK: f32 = 0.25;

/// `sound` in `set`, as interleaved stereo at 48 kHz peaking at [`PEAK`] less
/// its own quieting, before any volume. It ends once 40 dB below its peak.
pub fn render(set: SoundSet, sound: Sound) -> Vec<f32> {
    if set == SoundSet::Discord {
        return render_discord(sound);
    }
    let (notes, fade, loudness) = score(sound);
    let last = notes.iter().fold(0.0f32, |last, note| last.max(note.0));
    let mut dry = vec![0.0f32; ((last + 2.0) * RATE as f32) as usize];
    for &(start, midi, velocity) in notes {
        let hz = frequency(midi);
        let first = (start * RATE as f32) as usize;
        for (index, sample) in dry[first..].iter_mut().enumerate() {
            *sample += velocity * voice(set, hz, index as f32 / RATE as f32, velocity, fade);
        }
    }
    low_pass(
        &mut dry,
        if set.recorded() {
            SAMPLED_CUTOFF
        } else {
            3000.0
        },
    );

    let room = room();
    let length = (dry.len() + room[0].len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f32>::new();
    let forward = planner.plan_fft_forward(length);
    let inverse = planner.plan_fft_inverse(length);
    let spectrum = |samples: &[f32]| {
        let mut input = samples.to_vec();
        input.resize(length, 0.0);
        let mut output = forward.make_output_vec();
        forward
            .process(&mut input, &mut output)
            .expect("buffers sized by the plan");
        output
    };
    let sound = spectrum(&dry);
    let wet: Vec<Vec<f32>> = room
        .iter()
        .map(|response| {
            let mut product: Vec<_> = sound
                .iter()
                .zip(spectrum(response))
                .map(|(a, b)| a * b * ROOM / length as f32)
                .collect();
            // Real signals' products are real at either end; rounding aside.
            for end in [0, product.len() - 1] {
                product[end].im = 0.0;
            }
            let mut output = inverse.make_output_vec();
            inverse
                .process(&mut product, &mut output)
                .expect("buffers sized by the plan");
            output
        })
        .collect();

    let frames = dry.len() + room[0].len() - 1;
    let mut stereo: Vec<f32> = (0..frames)
        .flat_map(|frame| {
            let dry = dry.get(frame).copied().unwrap_or(0.0);
            [dry + wet[0][frame], dry + wet[1][frame]]
        })
        .collect();
    let peak = stereo
        .iter()
        .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
    let end = stereo
        .chunks(2)
        .rposition(|frame| frame.iter().any(|sample| sample.abs() > peak * 0.01))
        .map_or(0, |frame| frame + 1);
    stereo.truncate(end * 2);
    let gain = PEAK * 10f32.powf(loudness / 20.0) / peak;
    let tail = end.min(RATE as usize / 20);
    for (frame, pair) in stereo.chunks_mut(2).enumerate() {
        let left = end - frame;
        let fade = if left <= tail {
            (left as f32 / tail as f32).powi(2)
        } else {
            1.0
        };
        pair.iter_mut().for_each(|sample| *sample *= gain * fade);
    }
    stereo
}

/// A volume slider's percentage, up to 200%, as a gain. Loudness is heard on a
/// log scale, so the square spreads quiet settings along more of the slider.
/// At 200% the loudest sounds reach full scale.
pub fn gain(percent: u8) -> f32 {
    (f32::from(percent.min(200)) / 100.0).powi(2)
}

/// Plays `sound` once on `speaker`, a device id as in [`crate::voice::State`],
/// or the default output, at `volume` from [`gain`]. It's made and played on a
/// thread of its own, and overlaps any sound still playing.
pub fn play(set: SoundSet, sound: Sound, volume: f32, speaker: Option<&str>) {
    if volume <= 0.0 {
        return;
    }
    let speaker: Option<Arc<str>> = speaker.map(Into::into);
    let started = std::thread::Builder::new()
        .name("yapfast-sound".into())
        .spawn(move || {
            if set == SoundSet::Discord
                && let Some(pcm) = load_discord_event_pcm(sound)
            {
                if let Err(error) = write_audio(&pcm, speaker.as_deref(), |sample| {
                    (f32::from(sample) * volume)
                        .round()
                        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
                }) {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        ?sound,
                        "could not play a Discord sound"
                    );
                }
                return;
            }
            let mut samples = render(set, sound);
            samples.iter_mut().for_each(|sample| *sample *= volume);
            if let Err(error) = play_samples(&samples, speaker.as_deref()) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    ?sound,
                    "could not play a sound"
                );
            }
        });
    if let Err(error) = started {
        tracing::warn!(%error, "could not start a sound");
    }
}

const DISCORD_SOUNDS_VERSION: &str = "v1";
static DISCORD_SOUND_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);
#[cfg(feature = "discord")]
static DISCORD_SOUNDS_SYNCING: AtomicBool = AtomicBool::new(false);

/// Registers the on-disk directory holding decoded official Discord sounds
/// (`<data_dir>/discord-sounds`). Sounds are read on demand so idle RAM is zero.
pub fn set_discord_sound_dir(dir: PathBuf) {
    *DISCORD_SOUND_DIR
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(dir);
}

fn discord_sound_dir() -> Option<PathBuf> {
    DISCORD_SOUND_DIR
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub const fn discord_slot_key(sound: Sound) -> &'static str {
    match sound {
        Sound::Join => "join",
        Sound::Leave => "leave",
        Sound::Mute => "mute",
        Sound::Unmute => "unmute",
        Sound::Deafen => "deafen",
        Sound::Undeafen => "undeafen",
        Sound::Message => "message",
        Sound::Mention => "mention",
        Sound::ViewerJoin => "viewer_join",
        Sound::ViewerLeave => "viewer_leave",
        Sound::StreamStart => "stream_start",
        Sound::StreamStop => "stream_stop",
        Sound::PttOn => "ptt_on",
        Sound::PttOff => "ptt_off",
    }
}

const fn max_pcm_bytes(max_seconds: f32) -> usize {
    (max_seconds as usize + 1) * RATE as usize * 2 * std::mem::size_of::<i16>()
}

fn read_pcm_slot(dir: &Path, key: &str, max_seconds: f32) -> Option<Arc<[i16]>> {
    let path = dir.join(format!("{key}.pcm"));
    let meta = std::fs::metadata(&path).ok()?;
    let len = usize::try_from(meta.len()).ok()?;
    let limit = max_pcm_bytes(max_seconds);
    if len < 4 || len > limit || !len.is_multiple_of(4) {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() != len {
        return None;
    }
    let samples: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect();
    Some(Arc::from(samples))
}

#[cfg(any(feature = "discord", test))]
fn write_pcm_slot_atomic(dir: &Path, key: &str, pcm: &[i16]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{key}.pcm"));
    let tmp = dir.join(format!(".{key}.pcm.tmp"));
    let mut raw = Vec::with_capacity(pcm.len() * 2);
    for sample in pcm {
        raw.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(&tmp, &raw)?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::write(&path, &raw)?;
    }
    Ok(())
}

/// Loads a cached official Discord event sound from disk on demand (zero idle RAM).
pub fn load_discord_event_pcm(sound: Sound) -> Option<Arc<[i16]>> {
    let dir = discord_sound_dir()?;
    read_pcm_slot(&dir, discord_slot_key(sound), MAX_CUSTOM_EVENT_SECONDS)
}

/// Loads a cached official Discord incoming ring or outgoing ringback from disk.
pub fn load_discord_ring_pcm(incoming: bool) -> Option<Arc<[i16]>> {
    let dir = discord_sound_dir()?;
    let key = if incoming { "ring" } else { "ringback" };
    read_pcm_slot(&dir, key, MAX_CUSTOM_RING_SECONDS)
}

#[cfg(feature = "discord")]
fn discord_sound_cache_complete(dir: &Path) -> bool {
    if std::fs::read_to_string(dir.join(".version"))
        .ok()
        .as_deref()
        .map(str::trim)
        != Some(DISCORD_SOUNDS_VERSION)
    {
        return false;
    }
    yapfast_discord::sounds::DISCORD_SOUND_SLOTS
        .iter()
        .all(|slot| {
            let limit = max_pcm_bytes(if slot.ring {
                MAX_CUSTOM_RING_SECONDS
            } else {
                MAX_CUSTOM_EVENT_SECONDS
            });
            std::fs::metadata(dir.join(format!("{}.pcm", slot.key)))
                .ok()
                .and_then(|meta| usize::try_from(meta.len()).ok())
                .is_some_and(|len| len >= 4 && len <= limit && len.is_multiple_of(4))
        })
}

/// Downloads and decodes any missing official Discord sounds in the background
/// once per cache directory. Safe to call repeatedly; skips during tests and
/// whenever the local test server is active.
#[cfg(feature = "discord")]
pub fn ensure_discord_sounds_cached(handle: &tokio::runtime::Handle, dir: PathBuf) {
    if cfg!(test) || yapfast_discord::client::test_server().is_some() {
        return;
    }
    if discord_sound_cache_complete(&dir) {
        return;
    }
    if DISCORD_SOUNDS_SYNCING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    handle.spawn(async move {
        struct SyncGuard;
        impl Drop for SyncGuard {
            fn drop(&mut self) {
                DISCORD_SOUNDS_SYNCING.store(false, Ordering::Release);
            }
        }
        let _guard = SyncGuard;

        let missing: Vec<yapfast_discord::sounds::DiscordSoundSlot> =
            yapfast_discord::sounds::DISCORD_SOUND_SLOTS
                .iter()
                .copied()
                .filter(|slot| {
                    let max_s = if slot.ring {
                        MAX_CUSTOM_RING_SECONDS
                    } else {
                        MAX_CUSTOM_EVENT_SECONDS
                    };
                    let limit = max_pcm_bytes(max_s);
                    !std::fs::metadata(dir.join(format!("{}.pcm", slot.key)))
                        .ok()
                        .and_then(|meta| usize::try_from(meta.len()).ok())
                        .is_some_and(|len| len >= 4 && len <= limit && len.is_multiple_of(4))
                })
                .collect();
        if missing.is_empty() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(".version"), DISCORD_SOUNDS_VERSION);
            return;
        }
        let names: Vec<&str> = missing.iter().map(|slot| slot.webpack_name).collect();
        let fetched = match yapfast_discord::sounds::fetch_missing_mp3s(&names).await {
            Ok(map) => map,
            Err(error) => {
                tracing::warn!(%error, "could not download official Discord sounds");
                return;
            }
        };
        let dir_write = dir.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let mut decoded_cache: std::collections::HashMap<(&'static str, bool), Vec<i16>> =
                std::collections::HashMap::new();
            let mut written = 0usize;
            for slot in missing {
                let Some(mp3) = fetched.get(slot.webpack_name) else {
                    continue;
                };
                let cache_key = (slot.webpack_name, slot.ring);
                let pcm = match decoded_cache.entry(cache_key) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let max_s = if slot.ring {
                            MAX_CUSTOM_RING_SECONDS
                        } else {
                            MAX_CUSTOM_EVENT_SECONDS
                        };
                        match decode_custom_sound(mp3, "mp3", max_s) {
                            Ok(pcm) => entry.insert(pcm),
                            Err(error) => {
                                tracing::warn!(
                                    slot = slot.key,
                                    %error,
                                    "could not decode downloaded Discord sound"
                                );
                                continue;
                            }
                        }
                    }
                };
                if let Err(error) = write_pcm_slot_atomic(&dir_write, slot.key, pcm) {
                    tracing::warn!(
                        slot = slot.key,
                        %error,
                        "could not save decoded Discord sound"
                    );
                } else {
                    written += 1;
                }
            }
            let complete = yapfast_discord::sounds::DISCORD_SOUND_SLOTS
                .iter()
                .all(|slot| dir_write.join(format!("{}.pcm", slot.key)).exists());
            if complete {
                let _ = std::fs::write(dir_write.join(".version"), DISCORD_SOUNDS_VERSION);
            }
            (written, complete)
        })
        .await;
        if let Ok((written, complete)) = saved {
            tracing::info!(written, complete, "synced official Discord sound cache");
        }
    });
}

/// Sample rate used by all decoded custom and built-in UI sounds.
pub const CUSTOM_SOUND_RATE: u32 = RATE;

/// Maximum accepted raw custom sound file size (1 MiB).
pub const MAX_CUSTOM_SOUND_BYTES: usize = 1 << 20;
/// Maximum decoded duration for short event sounds.
pub const MAX_CUSTOM_EVENT_SECONDS: f32 = 4.0;
/// Maximum decoded duration for custom ring/ringback loops.
pub const MAX_CUSTOM_RING_SECONDS: f32 = 6.0;

const MOST_AT_ONCE: usize = 4;
const MIN_AUDIBLE_PEAK_I16: u16 = 16;
static PLAYING: AtomicUsize = AtomicUsize::new(0);

struct PlayingSlot;

impl PlayingSlot {
    fn acquire() -> Option<Self> {
        PLAYING
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MOST_AT_ONCE).then_some(count + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for PlayingSlot {
    fn drop(&mut self) {
        PLAYING.fetch_sub(1, Ordering::Release);
    }
}

/// Decodes a custom sound file (`.wav`, or `.ogg`/`.opus`/`.mp3`/`.flac` when
/// `discord` media decoding is compiled in) into 48 kHz interleaved stereo PCM
/// clipped to `max_seconds` and peak-limited to [`PEAK`].
pub fn decode_custom_sound(bytes: &[u8], ext: &str, max_seconds: f32) -> Result<Vec<i16>> {
    if bytes.is_empty() {
        bail!("the sound file is empty");
    }
    if bytes.len() > MAX_CUSTOM_SOUND_BYTES {
        bail!(
            "the sound file exceeds {} KiB",
            MAX_CUSTOM_SOUND_BYTES / 1024
        );
    }
    if !max_seconds.is_finite() || max_seconds <= 0.0 {
        bail!("invalid sound duration limit");
    }
    let max_frames = ((max_seconds * RATE as f32).ceil() as usize).max(1);
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();

    let mut samples = match ext.as_str() {
        "wav" => decode_wav_48k_stereo(bytes, max_frames)?,
        "ogg" | "opus" | "mp3" | "flac" => decode_compressed_48k_stereo(bytes, max_frames)?,
        other => bail!("unsupported sound format: .{other}"),
    };

    if samples.len() < 2 {
        bail!("the sound contains no audio");
    }
    if !samples.len().is_multiple_of(2) {
        samples.pop();
    }
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    if peak < MIN_AUDIBLE_PEAK_I16 {
        bail!("the sound is silent");
    }
    let max_allowed = PEAK * f32::from(i16::MAX);
    if f32::from(peak) > max_allowed {
        let scale = max_allowed / f32::from(peak);
        for sample in &mut samples {
            *sample = (f32::from(*sample) * scale).round() as i16;
        }
    }
    samples.shrink_to_fit();
    Ok(samples)
}

#[cfg(feature = "discord")]
fn decode_compressed_48k_stereo(bytes: &[u8], max_frames: usize) -> Result<Vec<i16>> {
    let mut pcm = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::soundboard::decode(bytes)
    }))
    .map_err(|_| anyhow::anyhow!("custom sound decoder failed"))??;
    pcm.truncate(max_frames.saturating_mul(2));
    Ok(pcm)
}

#[cfg(not(feature = "discord"))]
fn decode_compressed_48k_stereo(_bytes: &[u8], _max_frames: usize) -> Result<Vec<i16>> {
    bail!("compressed custom sounds require the discord feature; use .wav")
}

fn decode_wav_48k_stereo(bytes: &[u8], max_frames: usize) -> Result<Vec<i16>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("not a valid RIFF/WAVE file");
    }

    const FMT_PCM: u16 = 1;
    const FMT_IEEE_FLOAT: u16 = 3;
    const FMT_EXTENSIBLE: u16 = 0xFFFE;
    const SUBTYPE_PCM: [u8; 16] = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ];
    const SUBTYPE_FLOAT: [u8; 16] = [
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B,
        0x71,
    ];

    struct WavFormat {
        is_float: bool,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
        block_align: u16,
    }

    let mut fmt: Option<WavFormat> = None;
    let mut data_slice: Option<&[u8]> = None;
    let mut offset = 12usize;

    while offset.checked_add(8).is_some_and(|end| end <= bytes.len()) {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let payload_start = offset + 8;
        let payload_end = payload_start
            .checked_add(size)
            .filter(|&end| end <= bytes.len())
            .context("truncated WAV chunk")?;
        let payload = &bytes[payload_start..payload_end];

        if id == b"fmt " {
            if payload.len() < 16 {
                bail!("truncated WAV fmt chunk");
            }
            let tag = u16::from_le_bytes(payload[0..2].try_into().unwrap());
            let channels = u16::from_le_bytes(payload[2..4].try_into().unwrap());
            let sample_rate = u32::from_le_bytes(payload[4..8].try_into().unwrap());
            let block_align = u16::from_le_bytes(payload[12..14].try_into().unwrap());
            let bits_per_sample = u16::from_le_bytes(payload[14..16].try_into().unwrap());

            let is_float = match tag {
                FMT_PCM => false,
                FMT_IEEE_FLOAT => true,
                FMT_EXTENSIBLE => {
                    if payload.len() < 40 {
                        bail!("truncated extensible WAV fmt chunk");
                    }
                    let cb_size = u16::from_le_bytes(payload[16..18].try_into().unwrap());
                    if cb_size < 22 {
                        bail!("invalid extensible WAV fmt size");
                    }
                    let subformat: [u8; 16] = payload[24..40].try_into().unwrap();
                    if subformat == SUBTYPE_PCM {
                        false
                    } else if subformat == SUBTYPE_FLOAT {
                        true
                    } else {
                        bail!("unsupported WAV extensible format");
                    }
                }
                other => bail!("unsupported WAV format tag {other}"),
            };

            if !(1..=2).contains(&channels) {
                bail!("WAV must be mono or stereo");
            }
            if !(8_000..=96_000).contains(&sample_rate) {
                bail!("WAV sample rate {sample_rate} Hz is out of range (8000..=96000)");
            }
            let bits_ok = if is_float {
                bits_per_sample == 32
            } else {
                matches!(bits_per_sample, 8 | 16 | 24 | 32)
            };
            if !bits_ok {
                bail!("unsupported WAV bit depth {bits_per_sample}");
            }
            if block_align != channels * (bits_per_sample / 8) {
                bail!("inconsistent WAV block alignment");
            }

            fmt = Some(WavFormat {
                is_float,
                channels,
                sample_rate,
                bits_per_sample,
                block_align,
            });
        } else if id == b"data" {
            data_slice = Some(payload);
        }

        // RIFF chunks are padded to even byte boundaries.
        offset = payload_end.saturating_add(size & 1);
    }

    let fmt = fmt.context("WAV file missing fmt chunk")?;
    let data = data_slice.context("WAV file missing data chunk")?;
    let frame_bytes = usize::from(fmt.block_align);
    let max_src_frames = ((max_frames as f64 * f64::from(fmt.sample_rate) / f64::from(RATE)).ceil()
        as usize)
        .saturating_add(2);
    let src_frames = (data.len() / frame_bytes).min(max_src_frames);
    if src_frames == 0 {
        bail!("WAV data chunk is empty");
    }

    let bytes_per_sample = usize::from(fmt.bits_per_sample / 8);
    let read_sample = |slice: &[u8]| -> f32 {
        match (fmt.is_float, fmt.bits_per_sample) {
            (false, 8) => (f32::from(slice[0]) - 128.0) / 128.0,
            (false, 16) => f32::from(i16::from_le_bytes([slice[0], slice[1]])) / 32768.0,
            (false, 24) => {
                let raw = i32::from_le_bytes([0, slice[0], slice[1], slice[2]]) >> 8;
                raw as f32 / 8_388_608.0
            }
            (false, 32) => {
                let raw = i32::from_le_bytes(slice[0..4].try_into().unwrap());
                raw as f32 / 2_147_483_648.0
            }
            (true, 32) => {
                let val = f32::from_le_bytes(slice[0..4].try_into().unwrap());
                if val.is_finite() {
                    val.clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    };

    let mut src_stereo = Vec::with_capacity(src_frames * 2);
    for frame in 0..src_frames {
        let base = frame * frame_bytes;
        let left = read_sample(&data[base..base + bytes_per_sample]);
        let right = if fmt.channels == 2 {
            read_sample(&data[base + bytes_per_sample..base + 2 * bytes_per_sample])
        } else {
            left
        };
        src_stereo.push(left);
        src_stereo.push(right);
    }

    let out_f32 = if fmt.sample_rate == RATE {
        src_stereo
    } else {
        let out_frames =
            ((src_frames as f64 * f64::from(RATE) / f64::from(fmt.sample_rate)).floor() as usize)
                .min(max_frames);
        let mut resampled = Vec::with_capacity(out_frames * 2);
        let step = f64::from(fmt.sample_rate) / f64::from(RATE);
        for i in 0..out_frames {
            let pos = i as f64 * step;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let next = (idx + 1).min(src_frames - 1);
            let l = src_stereo[idx * 2] * (1.0 - frac) + src_stereo[next * 2] * frac;
            let r = src_stereo[idx * 2 + 1] * (1.0 - frac) + src_stereo[next * 2 + 1] * frac;
            resampled.push(l);
            resampled.push(r);
        }
        resampled
    };

    let peak_f32 = out_f32.iter().fold(0.0f32, |acc, s| acc.max(s.abs()));
    let scale = if peak_f32 > PEAK {
        PEAK / peak_f32
    } else {
        1.0
    };
    let mut pcm: Vec<i16> = out_f32
        .into_iter()
        .take(max_frames.saturating_mul(2))
        .map(|s| ((s * scale).clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
        .collect();
    pcm.shrink_to_fit();
    Ok(pcm)
}

/// Plays pre-decoded 48 kHz stereo PCM on `speaker` at `volume`, dropping excess
/// overlapping playbacks past [`MOST_AT_ONCE`].
pub fn play_decoded(samples: Arc<[i16]>, volume: f32, speaker: Option<&str>) {
    if volume <= 0.0 || samples.is_empty() {
        return;
    }
    let Some(slot) = PlayingSlot::acquire() else {
        return;
    };
    let speaker: Option<Arc<str>> = speaker.map(Into::into);
    let started = std::thread::Builder::new()
        .name("yapfast-custom-sound".into())
        .spawn(move || {
            let _slot = slot;
            if let Err(error) = write_audio(&samples, speaker.as_deref(), |sample| {
                (f32::from(sample) * volume)
                    .round()
                    .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
            }) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not play a custom sound"
                );
            }
        });
    if let Err(error) = started {
        tracing::warn!(%error, "could not start a custom sound");
    }
}

/// Dropping a settings preview discards its remaining audio without affecting
/// regular event sounds and active calls.
pub struct SoundPreview(Arc<AtomicBool>);

impl Drop for SoundPreview {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub fn preview(
    samples: impl FnOnce() -> Arc<[i16]> + Send + 'static,
    volume: f32,
    speaker: Option<&str>,
) -> Option<SoundPreview> {
    if volume <= 0.0 {
        return None;
    }
    let slot = PlayingSlot::acquire()?;
    let speaker = speaker.map(str::to_owned);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker = cancelled.clone();
    std::thread::Builder::new()
        .name("yapfast-sound-preview".into())
        .spawn(move || {
            let _slot = slot;
            let run = || -> Result<()> {
                if worker.load(Ordering::Acquire) {
                    return Ok(());
                }
                let samples = samples();
                let queue = Some(std::time::Duration::from_millis(40));
                let mut output = Output::<i16>::open_or_default(
                    speaker.as_deref(),
                    "Sound preview",
                    RATE,
                    2,
                    queue,
                )?;
                let mut chunk = [0i16; RATE as usize / 50 * 2];
                for part in samples.chunks(chunk.len()) {
                    if worker.load(Ordering::Acquire) {
                        output.flush();
                        return Ok(());
                    }
                    for (dst, &src) in chunk.iter_mut().zip(part) {
                        *dst = (f32::from(src) * volume)
                            .round()
                            .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                            as i16;
                    }
                    output.write(&chunk[..part.len()])?;
                }
                if worker.load(Ordering::Acquire) {
                    output.flush();
                } else {
                    output.drain()?;
                }
                Ok(())
            };
            if let Err(error) = run() {
                tracing::warn!(%error, "could not play a sound preview");
            }
        })
        .map_err(|error| tracing::warn!(%error, "could not start a sound preview"))
        .ok()?;
    Some(SoundPreview(cancelled))
}

/// Plays interleaved stereo samples to the end.
fn play_samples(samples: &[f32], speaker: Option<&str>) -> Result<()> {
    write_audio(samples, speaker, |value| {
        (value.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
    })
}

fn write_audio<T: Copy>(
    samples: &[T],
    speaker: Option<&str>,
    convert: impl Fn(T) -> i16,
) -> Result<()> {
    // Speakers that are gone play on the default ones.
    let mut output = Output::<i16>::open_or_default(speaker, "Sound", RATE, 2, None)
        .context("could not open the speakers")?;
    let mut chunk = [0i16; RATE as usize / 50 * 2];
    for part in samples.chunks(chunk.len()) {
        for (dst, &src) in chunk.iter_mut().zip(part) {
            *dst = convert(src);
        }
        output
            .write(&chunk[..part.len()])
            .context("could not play")?;
    }
    output.drain().context("could not finish playing")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sounds_are_short_quiet_and_fade_out() {
        for set in SoundSet::ALL {
            for sound in Sound::ALL {
                let samples = render(set, sound);
                let seconds = samples.len() as f32 / 2.0 / RATE as f32;
                assert!(
                    (0.2..1.5).contains(&seconds),
                    "{set:?} {sound:?} lasts {seconds} s"
                );
                let peak = samples
                    .iter()
                    .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
                let (_, _, loudness) = score(sound);
                let expected = PEAK * 10f32.powf(loudness / 20.0);
                assert!(
                    (peak - expected).abs() < 1e-3,
                    "{set:?} {sound:?} peaks at {peak}"
                );
                assert!(
                    samples[samples.len() - 2..].iter().all(|s| s.abs() < 1e-4),
                    "{set:?} {sound:?} ends silent"
                );
                assert!(
                    samples[..2].iter().all(|s| s.abs() < 1e-3),
                    "{set:?} {sound:?} starts without a click"
                );
            }
        }
    }

    #[test]
    fn discord_sound_set_is_distinct_clean_and_serde_compatible() {
        let json = serde_json::to_string(&SoundSet::Discord).unwrap();
        assert_eq!(json, "\"discord\"");
        let parsed: SoundSet = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, SoundSet::Discord);
        assert_eq!(SoundSet::ALL.last(), Some(&SoundSet::Discord));

        let rendered: Vec<(Sound, Vec<f32>)> = Sound::ALL
            .into_iter()
            .map(|sound| (sound, render(SoundSet::Discord, sound)))
            .collect();
        for (i, (a, sa)) in rendered.iter().enumerate() {
            assert!(
                sa.iter().all(|s| s.is_finite()),
                "{a:?} has non-finite sample"
            );
            for (b, sb) in &rendered[i + 1..] {
                assert_ne!(sa, sb, "{a:?} and {b:?} must sound distinct");
            }
        }
    }

    #[test]
    fn volume_follows_the_square_of_the_slider() {
        assert_eq!(gain(0), 0.0);
        assert_eq!(gain(100), 1.0);
        assert!((gain(50) - 0.25).abs() < 1e-6);
        assert_eq!(gain(200), 4.0);
        assert_eq!(gain(255), 4.0);
        // Twice as loud as their peak is full scale, and no further.
        let loudest = render(SoundSet::Felt, Sound::Join);
        let peak = loudest.iter().fold(0.0f32, |peak, s| peak.max(s.abs()));
        assert!(peak * gain(200) <= 1.0 + 1e-3);
    }

    fn make_pcm16_wav(sample_rate: u32, channels: u16, frames: usize, amplitude: i16) -> Vec<u8> {
        let block_align = channels * 2;
        let byte_rate = sample_rate * u32::from(block_align);
        let data_bytes = (frames * usize::from(block_align)) as u32;
        let riff_size = 36 + data_bytes;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let sample = if i % 2 == 0 { amplitude } else { -amplitude };
            for _ in 0..channels {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn decode_custom_wav_validates_resamples_and_peak_limits() {
        // 24 kHz mono loud PCM16 should resample to ~2x frames stereo at 48 kHz
        // and limit peak to PEAK * i16::MAX (~8192).
        let wav = make_pcm16_wav(24_000, 1, 240, 28_000);
        let pcm = decode_custom_sound(&wav, "wav", MAX_CUSTOM_EVENT_SECONDS).unwrap();
        assert!(pcm.len() >= 900 && pcm.len() <= 964 && pcm.len().is_multiple_of(2));
        let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak <= (PEAK * f32::from(i16::MAX)) as u16 + 2);
        assert!(peak > 4000);

        // Silent WAV must fail.
        let silent = make_pcm16_wav(48_000, 2, 480, 0);
        assert!(decode_custom_sound(&silent, ".wav", 4.0).is_err());

        // Oversized buffer or invalid format must fail.
        let big = vec![0u8; MAX_CUSTOM_SOUND_BYTES + 1];
        assert!(decode_custom_sound(&big, "wav", 4.0).is_err());
        assert!(decode_custom_sound(b"not wav", "wav", 4.0).is_err());
        assert!(decode_custom_sound(&wav, "exe", 4.0).is_err());
    }

    #[cfg(feature = "discord")]
    #[test]
    fn decode_custom_mp3_and_ogg_respects_peak_and_duration() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testing/fixtures");
        let mp3 = std::fs::read(dir.join("soundboard-tone.mp3")).unwrap();
        let ogg = std::fs::read(dir.join("voice-tone.ogg")).unwrap();
        for (bytes, ext) in [(mp3.as_slice(), "mp3"), (ogg.as_slice(), "ogg")] {
            let pcm = decode_custom_sound(bytes, ext, 1.0).unwrap();
            assert!(pcm.len() <= RATE as usize * 2);
            assert!(pcm.len().is_multiple_of(2));
            let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
            assert!(peak <= (PEAK * f32::from(i16::MAX)) as u16 + 2);
            assert!(peak > 100);
        }
    }

    #[test]
    fn discord_sound_disk_cache_reads_valid_pcm_and_rejects_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        set_discord_sound_dir(dir.path().to_path_buf());
        assert!(load_discord_event_pcm(Sound::Join).is_none());
        assert!(load_discord_ring_pcm(true).is_none());

        let sample = vec![120i16, -120, 240, -240];
        write_pcm_slot_atomic(dir.path(), discord_slot_key(Sound::Join), &sample).unwrap();
        write_pcm_slot_atomic(dir.path(), "ring", &sample).unwrap();
        assert_eq!(
            load_discord_event_pcm(Sound::Join).as_deref(),
            Some(sample.as_slice())
        );
        assert_eq!(
            load_discord_ring_pcm(true).as_deref(),
            Some(sample.as_slice())
        );
        assert!(load_discord_ring_pcm(false).is_none());

        // Odd-byte (corrupt) PCM file must be rejected cleanly.
        std::fs::write(dir.path().join("leave.pcm"), [1u8, 2, 3]).unwrap();
        assert!(load_discord_event_pcm(Sound::Leave).is_none());
    }
}
