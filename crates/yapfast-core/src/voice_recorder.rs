//! Microphone recorder for Discord voice messages (48 kHz mono -> OggOpus + waveform).

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Result, bail};
use yapfast_discord::ogg_opus::{EncodedVoiceMessage, encode_voice_message};

const SAMPLE_RATE: u32 = 48_000;
const CHUNK_SAMPLES: usize = 480; // 10 ms at 48 kHz mono
const MAX_SAMPLES: usize = 48_000 * 1200; // hard 20-minute cap
const LIVE_BARS: usize = 32;

/// Live voice-message recording session backed by a dedicated audio capture thread.
pub struct VoiceRecorder {
    stop: Arc<AtomicBool>,
    recorded_ms: Arc<AtomicU64>,
    live_bars: Arc<Mutex<Vec<f32>>>,
    handle: Option<JoinHandle<Result<Vec<i16>>>>,
}

impl VoiceRecorder {
    /// Starts capturing 48 kHz mono PCM from `microphone` (or system default).
    pub fn start(microphone: Option<String>) -> Result<Self> {
        let mut input = crate::audio_io::Input::<i16>::open(
            microphone.as_deref(),
            "Yapfast Voice Message",
            SAMPLE_RATE,
            1,
            Duration::from_millis(10),
        )?;
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_ms = Arc::new(AtomicU64::new(0));
        let live_bars = Arc::new(Mutex::new(vec![0.08f32; LIVE_BARS]));

        let stop_flag = stop.clone();
        let ms_counter = recorded_ms.clone();
        let bars_shared = live_bars.clone();

        let handle = thread::Builder::new()
            .name("yapfast-voice-rec".into())
            .spawn(move || {
                let mut pcm = Vec::with_capacity(SAMPLE_RATE as usize * 10);
                let mut chunk = [0i16; CHUNK_SAMPLES];
                let mut bar_acc = 0.0f64;
                let mut bar_chunks = 0u32;

                while !stop_flag.load(Ordering::Relaxed) {
                    if let Err(error) = input.read(&mut chunk) {
                        tracing::warn!(%error, "voice message microphone read stopped");
                        break;
                    }
                    let remaining = MAX_SAMPLES.saturating_sub(pcm.len());
                    if remaining == 0 {
                        break;
                    }
                    let take = remaining.min(chunk.len());
                    pcm.extend_from_slice(&chunk[..take]);
                    let ms = (pcm.len() as u64 * 1000) / u64::from(SAMPLE_RATE);
                    ms_counter.store(ms, Ordering::Relaxed);

                    let sum_sq: f64 = chunk[..take]
                        .iter()
                        .map(|&s| {
                            let f = f64::from(s) / 32768.0;
                            f * f
                        })
                        .sum();
                    let rms = (sum_sq / take.max(1) as f64).sqrt();
                    bar_acc = bar_acc.max(rms);
                    bar_chunks += 1;
                    if bar_chunks >= 8 {
                        let level = (bar_acc.sqrt() * 1.6).clamp(0.08, 1.0) as f32;
                        if let Ok(mut bars) = bars_shared.lock() {
                            if bars.len() >= LIVE_BARS {
                                bars.remove(0);
                            }
                            bars.push(level);
                        }
                        bar_acc = 0.0;
                        bar_chunks = 0;
                    }
                }
                Ok(pcm)
            })?;

        Ok(Self {
            stop,
            recorded_ms,
            live_bars,
            handle: Some(handle),
        })
    }

    /// Returns `(elapsed_ms, live_waveform_bars)` for the composer recording bar.
    pub fn live_snapshot(&self) -> (u64, Vec<f32>) {
        let ms = self.recorded_ms.load(Ordering::Relaxed);
        let bars = self
            .live_bars
            .lock()
            .map(|b| b.clone())
            .unwrap_or_else(|_| vec![0.08; LIVE_BARS]);
        (ms, bars)
    }

    /// Stops recording and discards captured audio.
    pub fn cancel(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Stops recording and encodes captured PCM to OggOpus + base64 waveform.
    pub fn finish(mut self) -> Result<EncodedVoiceMessage> {
        self.stop.store(true, Ordering::Relaxed);
        let Some(handle) = self.handle.take() else {
            bail!("voice recording already ended");
        };
        let pcm = handle
            .join()
            .map_err(|_| anyhow::anyhow!("voice recorder thread panicked"))??;
        if pcm.len() < SAMPLE_RATE as usize / 5 {
            bail!("Voice message is too short.");
        }
        encode_voice_message(&pcm)
    }
}

impl Drop for VoiceRecorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
