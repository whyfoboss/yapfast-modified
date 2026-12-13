//! One outstanding OS query. Only the UI thread reads the UI cache counters.
use super::*;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use yapfast_core::process_stats::{self, ProcessMemory};

fn revision() -> u64 {
    #[cfg(feature = "discord")]
    {
        yapfast_core::stream_worker::worker_revision()
    }
    #[cfg(not(feature = "discord"))]
    {
        0
    }
}
struct Sample {
    generation: u64,
    revision: u64,
    main: Option<ProcessMemory>,
    workers: Vec<(u32, Option<ProcessMemory>)>,
}
impl Sample {
    fn take(generation: u64) -> Self {
        let revision = revision();
        let main = process_stats::current_process();
        #[cfg(feature = "discord")]
        let workers = yapfast_core::stream_worker::active_worker_pids()
            .into_iter()
            .map(|(pid, _)| (pid, process_stats::process_by_pid(pid)))
            .collect();
        #[cfg(not(feature = "discord"))]
        let workers = Vec::new();
        Self {
            generation,
            revision,
            main,
            workers,
        }
    }
}

#[derive(Default)]
pub(super) struct Monitor {
    generation: u64,
    pending: Option<Receiver<Sample>>,
    #[cfg(test)]
    sampler: Option<Arc<dyn Fn(u64) -> Sample + Send + Sync>>,
}
fn visible(window: &YapfastWindow) -> bool {
    !SURFACE_PAUSED.get()
        && window.get_settings_open()
        && window.get_settings_section() == 6
        && window.get_resource_monitor_open()
}
fn mib(bytes: u64) -> f64 {
    bytes as f64 / 1048576.0
}
fn memory(mem: Option<ProcessMemory>) -> String {
    mem.map(|m| {
        format!(
            "{:.1} MiB / {:.1} MiB · {} {}",
            mib(m.private_bytes),
            mib(m.working_set_bytes),
            m.handle_count,
            i18n::tr("handles", "дескр.")
        )
    })
    .unwrap_or_else(|| i18n::tr("unavailable", "недоступно").into())
}
impl Adapter {
    pub(super) fn stop_resource_monitor(&mut self, window: Option<&YapfastWindow>) {
        self.resource_monitor_timer.stop();
        self.monitor.generation = self.monitor.generation.wrapping_add(1);
        if let Some(window) = window {
            window.set_resource_monitor_open(false);
            window.set_resource_monitor_text(Default::default());
        }
    }
    pub(super) fn sync_monitor(&mut self, window: &YapfastWindow, hidden: bool) {
        if hidden || !visible(window) {
            if self.resource_monitor_timer.running() {
                self.resource_monitor_timer.stop();
                self.monitor.generation = self.monitor.generation.wrapping_add(1);
                window.set_resource_monitor_text(Default::default());
            }
            return;
        }
        if self.resource_monitor_timer.running() {
            return;
        }
        let weak = window.as_weak();
        let state = self.weak.clone();
        self.resource_monitor_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                if let (Some(window), Some(state)) = (weak.upgrade(), state.upgrade())
                    && let Ok(mut ad) = state.try_borrow_mut()
                {
                    ad.monitor_tick(&window);
                }
            },
        );
        self.monitor_tick(window);
    }
    pub(super) fn monitor_ready(&mut self, window: &YapfastWindow) {
        let Some(rx) = &self.monitor.pending else {
            return;
        };
        let result = rx.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return;
        }
        self.monitor.pending = None;
        if !visible(window) || !self.resource_monitor_timer.running() {
            return;
        }
        if let Ok(sample) = result
            && self.monitor.generation == sample.generation
        {
            let text = if sample.revision == revision() {
                self.monitor_text(sample)
            } else {
                i18n::tr(
                    "Workers changed, refreshing…",
                    "Состав процессов изменился, обновление…",
                )
                .to_string()
            };
            window.set_resource_monitor_text(text.into());
        }
    }
    pub(super) fn monitor_tick(&mut self, window: &YapfastWindow) {
        if !visible(window) {
            self.sync_monitor(window, true);
            return;
        }
        self.monitor_ready(window);
        if self.monitor.pending.is_some() || !self.resource_monitor_timer.running() {
            return;
        }
        let generation = self.monitor.generation;
        let (tx, rx) = mpsc::sync_channel(1);
        self.monitor.pending = Some(rx);
        let weak = window.as_weak();
        #[cfg(test)]
        let sampler = self.monitor.sampler.clone();
        drop(self.runtime.handle().spawn_blocking(move || {
            #[cfg(test)]
            let sample =
                sampler.map_or_else(|| Sample::take(generation), |sample| sample(generation));
            #[cfg(not(test))]
            let sample = Sample::take(generation);
            if tx.send(sample).is_ok() {
                let _ = weak.upgrade_in_event_loop(|w| w.invoke_resource_monitor_ready());
            }
        }));
    }
    fn monitor_text(&self, sample: Sample) -> String {
        use std::fmt::Write;
        let total = sample.workers.iter().fold(sample.main, |acc, (_, w)| {
            let mut all = acc?;
            let w = w.as_ref()?;
            all.private_bytes = all.private_bytes.saturating_add(w.private_bytes);
            all.working_set_bytes = all.working_set_bytes.saturating_add(w.working_set_bytes);
            all.handle_count = all.handle_count.saturating_add(w.handle_count);
            Some(all)
        });
        let voice = &self.app.state.voice;
        let hidden = voice
            .watching
            .iter()
            .filter(|w| w.frames.as_ref().is_some_and(|f| !f.watch_visible()))
            .count();
        let feeds = voice
            .participants
            .iter()
            .filter(|p| p.video.is_some())
            .count();
        let (count, previews) = pictures::preview_cache_stats();
        let reason = match self.high_res_timer_reason {
            "voice_call" => i18n::tr("call", "звонок"),
            "camera_preview" => i18n::tr("camera preview", "просмотр камеры"),
            "video_player" => i18n::tr("video player", "видеоплеер"),
            _ => i18n::tr("idle", "выкл."),
        };
        let mut text = format!(
            "{} (Private / WS): {}\n{} (Private / WS): {}\n{}: {} (~{:.1} MiB) · {}: ~{:.1} MiB\n{}: {} · {}: {} ({} {}) · {}: {} · {}: {} · 1 ms: {}",
            i18n::tr("Main process", "Основной процесс"),
            memory(sample.main),
            i18n::tr("Sum over processes", "Сумма по процессам"),
            memory(total),
            i18n::tr("Previews", "Превью"),
            count,
            mib(previews as u64),
            i18n::tr("emoji", "эмодзи"),
            mib(self.animations.cache_bytes() as u64),
            i18n::tr("Image decoders", "Декодеры картинок"),
            pictures::active_decoder_count(),
            i18n::tr("subscriptions", "подписки"),
            voice.watching.len(),
            i18n::tr("hidden", "скрыто"),
            hidden,
            i18n::tr("camera feeds", "источники камер"),
            feeds,
            i18n::tr("converters", "конвертеры"),
            self.converters.borrow().count(),
            reason
        );
        for (pid, w) in sample.workers {
            let _ = write!(
                text,
                "\n{} PID {pid}: {}",
                i18n::tr("Worker", "Рабочий процесс"),
                memory(w)
            );
        }
        text
    }
}

#[cfg(all(test, feature = "discord"))]
#[test]
fn resource_monitor_rejects_late_results_and_keeps_one_sampler() {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let (window, state, _dir) = super::tests::discord_server_window();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let (go, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let (entered, observe) = mpsc::channel();
    state.borrow_mut().monitor.sampler = Some(Arc::new(move |generation| {
        let n = count.fetch_add(1, Ordering::Relaxed);
        entered.send(n).unwrap();
        if n == 0 {
            wait.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
        let revision = if n == 1 {
            revision().wrapping_add(1)
        } else {
            revision()
        };
        Sample {
            generation,
            revision,
            main: Some(ProcessMemory {
                private_bytes: 4 << 20,
                working_set_bytes: 9 << 20,
                handle_count: 9,
                ..Default::default()
            }),
            workers: vec![(
                5,
                Some(ProcessMemory {
                    pid: 5,
                    private_bytes: 2 << 20,
                    working_set_bytes: 5 << 20,
                    handle_count: 12,
                    ..Default::default()
                }),
            )],
        }
    }));
    let settle = || {
        let start = std::time::Instant::now();
        while state.borrow().monitor.pending.is_some() {
            window.invoke_resource_monitor_ready();
            std::thread::yield_now();
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    };
    window.set_settings_open(true);
    window.set_settings_section(6);
    window.set_resource_monitor_open(true);
    window.invoke_resource_monitor_toggled(true);
    assert_eq!(observe.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    for _ in 0..50 {
        state.borrow_mut().monitor_tick(&window);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    state.borrow_mut().sync_monitor(&window, true);
    assert!(!state.borrow().resource_monitor_timer.running());
    go.send(()).unwrap();
    settle();
    assert!(window.get_resource_monitor_text().is_empty());
    state.borrow_mut().sync_monitor(&window, false);
    settle();
    assert!(!window.get_resource_monitor_text().contains("MiB"));
    state.borrow_mut().monitor_tick(&window);
    settle();
    assert!(
        window
            .get_resource_monitor_text()
            .contains("6.0 MiB / 14.0 MiB · 21")
    );
    window.set_settings_section(1);
    state.borrow_mut().monitor_tick(&window);
    assert!(!state.borrow().resource_monitor_timer.running());
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}
