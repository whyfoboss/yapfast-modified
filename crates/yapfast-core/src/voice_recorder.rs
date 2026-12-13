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
    terminal_error: Arc<Mutex<Option<String>>>,
    max_reached: Arc<AtomicBool>,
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
        Self::start_with_reader_and_limit(MAX_SAMPLES, move |chunk| input.read(chunk))
    }

    /// Starts a recorder backed by an arbitrary PCM chunk reader (used in tests
    /// to avoid opening real OS microphone hardware).
    #[doc(hidden)]
    pub fn start_with_reader<F>(max_samples: usize, read_chunk: F) -> Result<Self>
    where
        F: FnMut(&mut [i16]) -> Result<()> + Send + 'static,
    {
        Self::start_with_reader_and_limit(max_samples, read_chunk)
    }

    fn start_with_reader_and_limit<F>(max_samples: usize, mut read_chunk: F) -> Result<Self>
    where
        F: FnMut(&mut [i16]) -> Result<()> + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let recorded_ms = Arc::new(AtomicU64::new(0));
        let live_bars = Arc::new(Mutex::new(vec![0.08f32; LIVE_BARS]));
        let terminal_error = Arc::new(Mutex::new(None));
        let max_reached = Arc::new(AtomicBool::new(false));

        let stop_flag = stop.clone();
        let ms_counter = recorded_ms.clone();
        let bars_shared = live_bars.clone();
        let err_shared = terminal_error.clone();
        let max_flag = max_reached.clone();

        let handle = thread::Builder::new()
            .name("yapfast-voice-rec".into())
            .spawn(move || {
                let mut pcm = Vec::with_capacity((SAMPLE_RATE as usize * 10).min(max_samples));
                let mut chunk = [0i16; CHUNK_SAMPLES];
                let mut bar_acc = 0.0f64;
                let mut bar_chunks = 0u32;

                while !stop_flag.load(Ordering::Acquire) {
                    if let Err(error) = read_chunk(&mut chunk) {
                        tracing::warn!(%error, "voice message microphone read stopped");
                        if let Ok(mut slot) = err_shared.lock() {
                            *slot = Some(error.to_string());
                        }
                        return Err(error);
                    }
                    let remaining = max_samples.saturating_sub(pcm.len());
                    if remaining == 0 {
                        max_flag.store(true, Ordering::Release);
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
                    if pcm.len() >= max_samples {
                        max_flag.store(true, Ordering::Release);
                        break;
                    }
                }
                Ok(pcm)
            })?;

        Ok(Self {
            stop,
            recorded_ms,
            live_bars,
            terminal_error,
            max_reached,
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

    /// Returns the terminal microphone error if capture failed asynchronously.
    pub fn terminal_error(&self) -> Option<String> {
        self.terminal_error
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Whether capture stopped because the maximum voice-message duration was reached.
    pub fn max_duration_reached(&self) -> bool {
        self.max_reached.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Stops recording and discards captured audio.
    pub fn cancel(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Stops recording and encodes captured PCM to OggOpus + base64 waveform.
    pub fn finish(mut self) -> Result<EncodedVoiceMessage> {
        self.stop.store(true, Ordering::Release);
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
        self.stop.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn voice_recorder_handles_mic_failure_max_duration_and_repeated_cancel() {
        // Microphone error surfaces through `terminal_error()` and `finish()`.
        let rec_err = VoiceRecorder::start_with_reader(MAX_SAMPLES, |_chunk| {
            bail!("simulated microphone unplugged")
        })
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while rec_err.terminal_error().is_none() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(rec_err.terminal_error().is_some());
        assert!(rec_err.finish().is_err());

        // Reaching maximum duration stops capture cleanly and allows encoding.
        let cap = SAMPLE_RATE as usize / 2; // 0.5 s synthetic cap
        let rec_max = VoiceRecorder::start_with_reader(cap, |chunk| {
            for (i, sample) in chunk.iter_mut().enumerate() {
                *sample = if i % 2 == 0 { 1200 } else { -1200 };
            }
            Ok(())
        })
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !rec_max.max_duration_reached() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(rec_max.max_duration_reached());
        let (elapsed_ms, bars) = rec_max.live_snapshot();
        assert_eq!(elapsed_ms, 500);
        assert_eq!(bars.len(), LIVE_BARS);
        let encoded = rec_max.finish().expect("max duration clip should encode");
        assert!(!encoded.ogg.is_empty());

        // Repeated start/cancel cycles release capture threads cleanly.
        let live_threads = Arc::new(AtomicUsize::new(0));
        for _ in 0..8 {
            struct DropCount(Arc<AtomicUsize>);
            impl Drop for DropCount {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            live_threads.fetch_add(1, Ordering::AcqRel);
            let guard = DropCount(live_threads.clone());
            let rec = VoiceRecorder::start_with_reader(MAX_SAMPLES, move |chunk| {
                let _keep = &guard;
                chunk.fill(0);
                thread::sleep(Duration::from_millis(2));
                Ok(())
            })
            .unwrap();
            rec.cancel();
        }
        assert_eq!(live_threads.load(Ordering::Acquire), 0);
    }
}
