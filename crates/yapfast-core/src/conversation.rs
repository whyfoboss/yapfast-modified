//! Mono, time-stamped call contributions retained once per call. Mixing and
//! Opus work happen only in the selected worker's background remux job.
use crate::{media_fx::CallFx, mux::AudioSample, volume::soft_clip};
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use yapfast_discord::opus;
const SAMPLES: usize = 960;
const RECORD: usize = 8 + 2 * SAMPLES;
const MAX: usize = 3600;

#[cfg(windows)]
fn monotonic() -> i64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let frequency = *FREQ.get_or_init(|| {
        let mut n = 0;
        // SAFETY: Both Win32 calls write to one initialized i64.
        unsafe { QueryPerformanceFrequency(&mut n) }.expect("performance frequency");
        n
    });
    let mut value = 0;
    // SAFETY: value remains writable throughout the synchronous call.
    unsafe { QueryPerformanceCounter(&mut value) }.expect("performance counter");
    (value as i128 * 1000000 / frequency as i128) as i64
}
#[cfg(not(windows))]
fn monotonic() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as i64
}
fn stamp(at: Instant) -> i64 {
    let now = Instant::now();
    monotonic() + at.saturating_duration_since(now).as_micros() as i64
        - now.saturating_duration_since(at).as_micros() as i64
}

#[derive(Clone)]
struct Block {
    at: Instant,
    mic: bool,
    data: Arc<[i16; SAMPLES]>,
}

#[derive(Default)]
pub(crate) struct History {
    mic: bool,
    people: bool,
    game: Option<Instant>,
    blocks: VecDeque<Block>,
}
impl History {
    pub fn configure(&mut self, active: bool, p: CallFx) {
        let (mic, people) = (active && p.mic, active && p.people);
        if active && p.game {
            self.game.get_or_insert_with(Instant::now);
        } else {
            self.game = None;
        }
        if (mic, people) != (self.mic, self.people) {
            self.blocks.retain(|b| if b.mic { mic } else { people });
            if !mic && !people {
                self.blocks = VecDeque::new();
            }
            self.mic = mic;
            self.people = people;
        }
    }
    #[cfg(any(test, feature = "test-fixtures"))]
    pub(crate) fn game_since(&mut self, at: Instant) {
        self.game = Some(at);
    }
    pub fn mic(&self) -> bool {
        self.mic
    }
    pub fn people(&self) -> bool {
        self.people
    }
    pub fn push(&mut self, at: Instant, mic: bool, samples: &[f32; SAMPLES]) {
        while self.blocks.len() >= MAX
            || self
                .blocks
                .front()
                .is_some_and(|b| at.saturating_duration_since(b.at) > Duration::from_secs(36))
        {
            self.blocks.pop_front();
        }
        if samples.iter().all(|x| x.abs() < 0.00003) {
            return;
        }
        self.blocks.push_back(Block {
            at,
            mic,
            data: Arc::new(samples.map(|x| soft_clip(x * 32767.))),
        });
    }
    pub fn snapshot(&self, cut: Instant) -> Snapshot {
        Snapshot {
            cut: stamp(cut),
            game: self.game.map(stamp),
            blocks: self
                .blocks
                .iter()
                .filter(|b| b.at <= cut)
                .cloned()
                .collect(),
        }
    }
}

pub(crate) struct Snapshot {
    cut: i64,
    game: Option<i64>,
    blocks: Vec<Block>,
}
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Transfer {
    cut: i64,
    game: Option<i64>,
    name: Option<String>,
}

impl Snapshot {
    pub fn publish(self) -> Result<Transfer> {
        let mut transfer = Transfer {
            cut: self.cut,
            game: self.game,
            name: None,
        };
        if !self.blocks.is_empty() {
            #[cfg(windows)]
            {
                transfer.name = Some(crate::frames::snapshot::publish(
                    self.blocks.len() * RECORD,
                    move |out| {
                        let now = Instant::now();
                        let base = stamp(now);
                        for (b, dst) in self.blocks.iter().zip(out.chunks_exact_mut(RECORD)) {
                            let ts = base - now.saturating_duration_since(b.at).as_micros() as i64;
                            dst[..8].copy_from_slice(&ts.to_le_bytes());
                            for (s, v) in b.data.iter().zip(dst[8..].chunks_exact_mut(2)) {
                                v.copy_from_slice(&s.to_le_bytes());
                            }
                        }
                    },
                )?);
            }
            #[cfg(not(windows))]
            anyhow::bail!("Conversation clips require Windows");
        }
        Ok(transfer)
    }
}
impl Transfer {
    pub fn cutoff(&self) -> Instant {
        Instant::now() - Duration::from_micros((monotonic() - self.cut).max(0) as u64)
    }
    pub fn game_at(&self, at: Instant) -> bool {
        self.game.is_some_and(|t| stamp(at) >= t) && stamp(at) <= self.cut
    }
    pub fn mix(&self, origin: Instant, duration: u64, audio: &mut Vec<AudioSample>) -> Result<()> {
        let Some(name) = &self.name else {
            return Ok(());
        };
        #[cfg(windows)]
        return crate::frames::snapshot::read(name, |data| {
            mix(data, stamp(origin), self.cut, duration, audio)
        });
        #[cfg(not(windows))]
        anyhow::bail!("Missing clip audio")
    }
}

fn mix(
    data: &[u8],
    origin: i64,
    cut: i64,
    duration: u64,
    audio: &mut Vec<AudioSample>,
) -> Result<()> {
    ensure!(data.len().is_multiple_of(RECORD) && data.len() / RECORD <= MAX);
    ensure!(duration <= 60000, "invalid replay timeline");
    let n = (duration as usize * 48).min(((cut - origin).max(0) * 48 / 1000) as usize);
    if n == 0 {
        return Ok(());
    }
    let mut timeline = vec![0f32; n.div_ceil(SAMPLES) * SAMPLES * 2];
    let mut decoder = opus::Decoder::new(2)?;
    let mut pcm = vec![0i16; 5760 * 2];
    for packet in audio.iter() {
        let len = decoder.decode(&packet.data, &mut pcm, false)?;
        let offset = packet.pts_ms as usize * 96;
        if offset < n * 2 {
            for (dst, &x) in timeline[offset..n * 2].iter_mut().zip(&pcm[..len * 2]) {
                *dst += x as f32;
            }
        }
    }
    for block in data.chunks_exact(RECORD) {
        let time = i64::from_le_bytes(block[..8].try_into()?);
        let offset = (time - origin) * 48 / 1000;
        for (i, pair) in block[8..].chunks_exact(2).enumerate() {
            let at = offset + i as i64;
            if at >= 0 && at < n as i64 {
                let x = i16::from_le_bytes([pair[0], pair[1]]) as f32;
                timeline[2 * at as usize] += x;
                timeline[2 * at as usize + 1] += x;
            }
        }
    }
    let mut encoder = opus::Encoder::new(2, opus::Application::Audio, 128000)?;
    let mut packet = [0u8; 4000];
    audio.clear();
    for (index, frame) in timeline.chunks_exact_mut(2 * SAMPLES).enumerate() {
        for v in frame.iter_mut() {
            *v = soft_clip(*v * 0.72) as f32 / 32768.;
        }
        let size = encoder.encode_float(frame, &mut packet)?;
        audio.push(AudioSample {
            pts_ms: index as u64 * 20,
            duration_samples: 960,
            data: packet[..size].to_vec(),
        });
    }
    Ok(())
}
