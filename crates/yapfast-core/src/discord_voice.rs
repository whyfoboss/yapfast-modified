//! Discord voice: a call over Yapfast's voice connection with its own audio, from asking
//! Discord to join until leaving.
use std::{future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};

use anyhow::{Result, bail, ensure};
use tokio::sync::{mpsc, watch};
use yapfast_discord::{
    ready::PRIVATE,
    service::{Discord, Live, Snapshot, Status, VoiceServer},
    stream::{self, StreamServer},
    voice::{Call as DiscordCall, MOVE_GRACE, live_microphone},
};

use crate::{
    camera::{self, Opening},
    discord_audio::{self, Capture, Hearing, Speakers},
    discord_video::{Filming, Watching as Cameras},
    ring::{Ringer, Tone},
    soundboard::Soundboard,
    stream_worker::{self, Report, Worker},
    voice::{
        CameraPhase, Chosen, Command, Link, LinkStats, Participant, Phase, Quality, SharePhase,
        Sharing, State, StreamQuality, StreamStats, Watching, devices,
    },
};

/// How long the call's details show a shared screen's last report: the
/// worker sends one each second while the stream is live.
const SENDING_STALE: Duration = Duration::from_secs(3);
/// How long an active voice call waits for a transiently disconnected Gateway
/// to return `Online` before ending the call and its watched streams.
const GATEWAY_OFFLINE_GRACE: Duration = Duration::from_secs(30);
/// Brief grace window before concluding a broadcaster stopped streaming, so
/// transient `voice_state` flickers during reconnects don't drop active watches.
const STREAMER_ABSENT_GRACE: Duration = Duration::from_secs(5);
/// Recheck delay while waiting inside [`STREAMER_ABSENT_GRACE`].
const STREAMER_ABSENT_RECHECK: Duration = Duration::from_secs(2);
const WATCH_LINK_BACKOFF_SECS: [u64; 6] = [1, 2, 4, 8, 15, 20];
const WATCH_FREEZE_BACKOFF_SECS: [u64; 5] = [1, 4, 8, 15, 20];

#[derive(Default)]
struct ReconnectBudget {
    attempts: u8,
    last_attempt: Option<std::time::Instant>,
    healthy_since: Option<std::time::Instant>,
}

impl ReconnectBudget {
    fn mark_healthy(&mut self, now: std::time::Instant) {
        self.healthy_since = Some(now);
    }

    fn clear_healthy(&mut self) {
        self.healthy_since = None;
    }

    fn reset_if_stale(&mut self, now: std::time::Instant) {
        if self
            .healthy_since
            .is_some_and(|since| now.duration_since(since) >= Duration::from_secs(60))
            || self
                .last_attempt
                .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(60))
        {
            self.attempts = 0;
        }
    }

    fn next_delay(&mut self, now: std::time::Instant, schedule_secs: &[u64]) -> Option<Duration> {
        self.reset_if_stale(now);
        let idx = usize::from(self.attempts);
        let secs = *schedule_secs.get(idx)?;
        self.attempts += 1;
        self.last_attempt = Some(now);
        self.healthy_since = None;
        Some(Duration::from_secs(secs))
    }

    /// Bounded exponential backoff capped at the last entry of `schedule_secs`.
    /// Keeps recovering a watched stream across 30–60 s network degradations
    /// while the user is actively watching and the broadcaster remains live.
    fn next_capped_delay(&mut self, now: std::time::Instant, schedule_secs: &[u64]) -> Duration {
        self.reset_if_stale(now);
        let idx = usize::from(self.attempts).min(schedule_secs.len().saturating_sub(1));
        let secs = schedule_secs[idx];
        self.attempts = self.attempts.saturating_add(1);
        self.last_attempt = Some(now);
        self.healthy_since = None;
        Duration::from_secs(secs)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchRecovery {
    /// Gateway is transiently offline or rejoining; keep the watch parked until Online.
    ParkForGateway,
    /// Retry opening the stream after this delay.
    Reconnect(Duration),
    /// Stop watching cleanly.
    Stop,
}

fn decide_watch_recovery(
    gateway_online: bool,
    permanent_end: bool,
    streamer_live: bool,
    not_live_since: &mut Option<std::time::Instant>,
    budget: &mut ReconnectBudget,
    is_freeze: bool,
    now: std::time::Instant,
) -> WatchRecovery {
    if permanent_end {
        return WatchRecovery::Stop;
    }
    if !gateway_online {
        return WatchRecovery::ParkForGateway;
    }
    if streamer_live {
        *not_live_since = None;
        let schedule = if is_freeze {
            &WATCH_FREEZE_BACKOFF_SECS[..]
        } else {
            &WATCH_LINK_BACKOFF_SECS[..]
        };
        return WatchRecovery::Reconnect(budget.next_capped_delay(now, schedule));
    }
    let absent_since = *not_live_since.get_or_insert(now);
    if now.saturating_duration_since(absent_since) < STREAMER_ABSENT_GRACE {
        WatchRecovery::Reconnect(STREAMER_ABSENT_RECHECK)
    } else {
        WatchRecovery::Stop
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GatewayTransition {
    NoChange,
    EnterGrace,
    FatalOffline,
    RecoveredSameSession,
    RecoveredNewSession,
}

/// Tracks Gateway connectivity and session identity across transient drops so an
/// active call and its watched streams survive short Gateway reconnects.
struct GatewayGrace {
    active_session: Option<String>,
    offline_since: Option<tokio::time::Instant>,
}

impl GatewayGrace {
    fn new(session: Option<String>) -> Self {
        Self {
            active_session: session,
            offline_since: None,
        }
    }

    fn is_offline(&self) -> bool {
        self.offline_since.is_some()
    }

    fn on_snapshot(
        &mut self,
        status: &Status,
        offline_fatal: bool,
        next_session: Option<&str>,
        now: tokio::time::Instant,
    ) -> GatewayTransition {
        if offline_fatal {
            return GatewayTransition::FatalOffline;
        }
        match status {
            Status::Offline(_) | Status::Connecting => {
                if self.offline_since.is_none() {
                    self.offline_since = Some(now);
                    GatewayTransition::EnterGrace
                } else {
                    GatewayTransition::NoChange
                }
            }
            Status::Online => {
                let was_offline = self.offline_since.take().is_some();
                if was_offline {
                    let same = match (&self.active_session, next_session) {
                        (Some(prev), Some(next)) => prev == next,
                        (None, None) => true,
                        _ => false,
                    };
                    if same {
                        GatewayTransition::RecoveredSameSession
                    } else {
                        self.active_session = next_session.map(str::to_owned);
                        GatewayTransition::RecoveredNewSession
                    }
                } else if next_session.is_some()
                    && self.active_session.is_some()
                    && next_session != self.active_session.as_deref()
                {
                    self.active_session = next_session.map(str::to_owned);
                    GatewayTransition::RecoveredNewSession
                } else {
                    if self.active_session.is_none() && next_session.is_some() {
                        self.active_session = next_session.map(str::to_owned);
                    }
                    GatewayTransition::NoChange
                }
            }
        }
    }
}

/// Adaptive cooldown for outgoing `POST /streams/{key}/preview` uploads so
/// HTTP 429 or transient errors back off smoothly without spamming retries.
#[derive(Debug, Default)]
pub(crate) struct PreviewBackoff {
    blocked_until: Option<std::time::Instant>,
    delay: Duration,
}

impl PreviewBackoff {
    pub(crate) fn can_upload(&self, now: std::time::Instant) -> bool {
        self.blocked_until.is_none_or(|until| now >= until)
    }

    pub(crate) fn note_ok(&mut self) {
        self.blocked_until = None;
        self.delay = Duration::ZERO;
    }

    pub(crate) fn note_error(&mut self, now: std::time::Instant, retry_after: Option<Duration>) {
        let next = match retry_after {
            Some(wait) => {
                let escalated = if self.delay.is_zero() {
                    Duration::from_secs(15)
                } else {
                    (self.delay * 2).min(Duration::from_secs(300))
                };
                wait.max(escalated).min(Duration::from_secs(300))
            }
            None => {
                if self.delay.is_zero() {
                    Duration::from_secs(30)
                } else {
                    (self.delay * 2).min(Duration::from_secs(120))
                }
            }
        };
        self.delay = next;
        self.blocked_until = Some(now + next);
    }
}

/// Going live: the worker capturing the screen, then the stream Discord
/// started for it.
struct Share {
    worker: Worker,
    reports: mpsc::UnboundedReceiver<Report>,
    /// The stream's key once Discord was asked to start it, so stopping ends
    /// it even before Discord answers.
    key: Option<String>,
    reconnect: ReconnectBudget,
    /// Uploading the stream's latest preview.
    preview: Option<tokio::task::JoinHandle<()>>,
    preview_backoff: Arc<std::sync::Mutex<PreviewBackoff>>,
    replay_synced: Option<bool>,
    pending_clip: bool,
}

impl Share {
    /// Starts the worker; Discord hears of the stream once there's something
    /// to show, so a cancelled dialog shares nothing.
    fn start(
        state: &mut State,
        quality: StreamQuality,
        include_audio_pid: Option<u32>,
    ) -> Result<Self> {
        // Tests and screenshots share colour bars instead of a screen.
        let source = if std::env::var_os("YAPFAST_STREAM_TEST_PATTERN").is_some() {
            stream_worker::Source::TestPattern
        } else {
            stream_worker::Source::Screen
        };
        let (worker, frames, reports) = Worker::share(source, quality, include_audio_pid)?;
        let mut worker = worker;
        if !crate::media_fx::current().call.game {
            let _ = worker.replay_sound(false);
        }
        state.sharing = Some(Sharing {
            phase: SharePhase::Choosing,
            frames: Arc::new(frames),
            viewers: vec![],
        });
        Ok(Self {
            worker,
            reports,
            key: None,
            reconnect: ReconnectBudget::default(),
            preview: None,
            preview_backoff: Arc::new(std::sync::Mutex::new(PreviewBackoff::default())),
            replay_synced: Some(stream_worker::instant_replay()),
            pending_clip: false,
        })
    }

    fn allow_reconnect(&mut self) -> Option<Duration> {
        const BACKOFF_SECS: [u64; 5] = [1, 2, 4, 8, 10];
        self.reconnect
            .next_delay(std::time::Instant::now(), &BACKOFF_SECS)
    }

    /// Uploads a preview of the stream, in place of one still uploading,
    /// respecting the privacy toggle and adaptive 429 backoff.
    fn show_preview(&mut self, discord: &Discord, thumbnail: String) {
        if stream_worker::hide_stream_preview() {
            if let Some(older) = self.preview.take() {
                older.abort();
            }
            return;
        }
        let Some(key) = self.key.clone() else { return };
        let allowed = self
            .preview_backoff
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .can_upload(std::time::Instant::now());
        if !allowed {
            return;
        }
        if let Some(older) = self.preview.take() {
            older.abort();
        }
        let discord = discord.clone();
        let backoff = self.preview_backoff.clone();
        self.preview = Some(tokio::spawn(async move {
            match discord.stream_preview(&key, &thumbnail).await {
                Ok(()) => {
                    backoff
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .note_ok();
                    tracing::debug!("uploaded the stream's preview");
                }
                Err(error) => {
                    let wait = yapfast_discord::api::rate_limit_wait(&error);
                    backoff
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .note_error(std::time::Instant::now(), wait);
                    tracing::warn!(
                        error = format!("{error:#}"),
                        rate_limited = wait.is_some(),
                        "could not upload the stream's preview"
                    );
                }
            }
        }));
    }

    /// Ends the stream on Discord, and the worker with it.
    fn stop(self, discord: &Discord, state: &mut State) {
        if let Some(preview) = &self.preview {
            preview.abort();
        }
        if self.pending_clip {
            state.report_clip_failed(
                "__local__".into(),
                crate::clock::tr(
                    "Stream stopped before the clip finished saving.",
                    "Трансляция остановилась до завершения сохранения клипа.",
                )
                .into(),
            );
        }
        drop(self.worker);
        if let Some(key) = &self.key {
            discord.end_stream(key);
        }
        state.sharing = None;
    }
}

fn clear_stopped_share_error(state: &mut State) {
    if state
        .error
        .as_deref()
        .is_some_and(|error| error.starts_with("Lost the stream connection:"))
    {
        state.error = None;
    }
}

/// The next report from the share's worker, or never without a share.
async fn next_report(share: &mut Option<Share>) -> Option<Report> {
    match share {
        Some(share) => share.reports.recv().await,
        None => std::future::pending().await,
    }
}

/// Asking Discord to start the stream, once frames flow.
type Starting = Option<Pin<Box<dyn Future<Output = Result<StreamServer>>>>>;

/// Discord's answer to going live, or never while it isn't asked.
async fn started(starting: &mut Starting) -> Result<StreamServer> {
    match starting {
        Some(starting) => starting.await,
        None => std::future::pending().await,
    }
}

/// How long the join sound may wait for the sounds to come.
const JOIN_SOUND_WAIT: Duration = Duration::from_secs(10);

/// What the soundboard's requests came to.
enum SoundEvent {
    /// Discord's own sounds.
    Defaults(Result<Arc<[yapfast_discord::soundboard::Sound]>>),
    /// The account's favourite sounds.
    Favorites(Result<Vec<String>>),
    /// Discord didn't play a sound for the others.
    Refused(String),
}

/// Joining the call: Discord's voice server, then connecting to it.
type Joining<'a> =
    Pin<Box<dyn Future<Output = Result<(VoiceServer, DiscordCall), (Step, anyhow::Error)>> + 'a>>;

/// Where joining a call failed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// Asking Discord's gateway to join, until it names a voice server.
    Asking,
    /// Connecting to that voice server.
    Connecting,
}

/// Logs why joining failed, and gives the error the call ends with, which
/// the UI shows: the gateway's own sentence, or the voice server's step.
fn join_failed(guild: &str, step: Step, error: anyhow::Error) -> anyhow::Error {
    tracing::warn!(
        error = format!("{error:#}"),
        kind = kind(guild),
        ?step,
        "could not join the Discord call"
    );
    match step {
        Step::Asking => error,
        Step::Connecting => {
            let shown = format!("Couldn't connect to Discord voice: {error}.");
            error.context(shown)
        }
    }
}

/// A server's voice channel or a DM's call, for the log.
fn kind(guild: &str) -> &'static str {
    if guild == PRIVATE { "DM" } else { "server" }
}

/// Connects to the voice server Discord assigned for `channel`.
fn connect<'a>(
    server: VoiceServer,
    guild: &'a str,
    channel: String,
    hearing: Arc<Hearing>,
) -> Joining<'a> {
    Box::pin(async move {
        match DiscordCall::connect_with_codecs(
            &server,
            guild,
            &channel,
            crate::decode::DECODES.to_vec(),
            hearing,
        )
        .await
        {
            Ok(call) => Ok((server, call)),
            Err(error) => Err((Step::Connecting, error)),
        }
    })
}

/// Ringing the others for a DM call this account started: whether Discord
/// let it ring them.
type Ringing = Option<Pin<Box<dyn Future<Output = Result<bool>> + Send>>>;

/// Whether ringing worked, or never while nothing is being rung.
async fn rung(ringing: &mut Ringing) -> Result<bool> {
    match ringing {
        Some(ringing) => ringing.await,
        None => std::future::pending().await,
    }
}

/// Watching someone's stream: Discord's answer, then a worker showing it.
struct Watch {
    restore: Option<String>,
    key: String,
    /// Whose stream it is, by Discord user id.
    user: String,
    generation: u64,
    opening: Starting,
    worker: Option<(Worker, mpsc::UnboundedReceiver<Report>)>,
    reconnect: ReconnectBudget,
    /// Whether Discord currently reports this stream as paused (`STREAM_UPDATE.paused`).
    paused: bool,
    /// Parked while Gateway is transiently offline or rejoining voice.
    waiting_for_gateway: bool,
    /// When `streamer_still_live` first turned false while online, for grace confirmation.
    not_live_since: Option<std::time::Instant>,
    replay_synced: Option<bool>,
    pending_clip: bool,
}

const MAX_STREAMS: usize = 4;
fn next_stream_revision() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl Watch {
    /// Plays the stream's sound at the volume chosen for it, times the
    /// speakers' and any active voice-attenuation duck factor.
    fn volume(&mut self, duck: f32) {
        if let Some((worker, _)) = self.worker.as_mut()
            && let Err(error) =
                worker.volume(crate::volume::heard(crate::volume::Kind::Stream, &self.user) * duck)
        {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not tell the stream worker"
            );
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if let Some((worker, _)) = self.worker.as_mut()
            && let Err(error) = worker.stream_paused(paused)
        {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not tell the stream worker about pause state"
            );
        }
    }

    fn start(discord: &Discord, guild: &str, channel: &str, user: &str, state: &mut State) -> Self {
        let key = stream::key(guild, channel, user);
        let name = state
            .participants
            .iter()
            .find(|person| person.id == user)
            .map_or_else(|| "Someone".into(), |person| person.user.clone());
        state.stream_revision = next_stream_revision();
        if !state.watching.iter().any(|w| w.user == user) {
            state.watching.push(Watching {
                user: user.to_owned(),
                name,
                opening: true,
                frames: None,
                viewers: vec![],
            });
        }
        state.reconnecting_watches.retain(|u| u != user);
        let (discord, asked) = (discord.clone(), key.clone());
        Self {
            key,
            user: user.to_owned(),
            restore: None,
            generation: 1,
            opening: Some(Box::pin(async move { discord.watch(&asked).await })),
            worker: None,
            reconnect: ReconnectBudget::default(),
            paused: false,
            waiting_for_gateway: false,
            not_live_since: None,
            replay_synced: None,
            pending_clip: false,
        }
    }

    fn park_for_gateway(&mut self, state: &mut State) {
        if self.pending_clip {
            self.pending_clip = false;
            state.report_clip_failed(
                self.user.clone(),
                crate::clock::tr(
                    "Stream disconnected before the clip finished saving.",
                    "Стрим отключился до завершения сохранения клипа.",
                )
                .into(),
            );
        }
        self.generation = self.generation.wrapping_add(1);
        self.opening = None;
        self.worker = None;
        self.replay_synced = None;
        self.waiting_for_gateway = true;
        self.reconnect.clear_healthy();
        if let Some(shown) = state.watching.iter_mut().find(|w| w.user == self.user) {
            shown.opening = true;
        }
        state.watch_stats.remove(&self.user);
        if !state.reconnecting_watches.iter().any(|u| u == &self.user) {
            state.reconnecting_watches.push(self.user.clone());
        }
    }

    fn schedule_reconnect(&mut self, discord: &Discord, state: &mut State, delay: Duration) {
        if self.pending_clip {
            self.pending_clip = false;
            state.report_clip_failed(
                self.user.clone(),
                crate::clock::tr(
                    "Stream reconnected before the clip finished saving — try again.",
                    "Стрим переподключился до завершения сохранения клипа — попробуйте снова.",
                )
                .into(),
            );
        }
        self.generation = self.generation.wrapping_add(1);
        self.worker = None;
        self.replay_synced = None;
        self.waiting_for_gateway = false;
        self.reconnect.clear_healthy();
        if let Some(shown) = state.watching.iter_mut().find(|w| w.user == self.user) {
            shown.opening = true;
        }
        state.watch_stats.remove(&self.user);
        if !state.reconnecting_watches.iter().any(|u| u == &self.user) {
            state.reconnecting_watches.push(self.user.clone());
        }
        let (discord, asked) = (discord.clone(), self.key.clone());
        self.opening = Some(Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            discord.rewatch(&asked).await
        }));
    }

    /// Shows the stream from `server`, in place of a worker showing it from
    /// the server it was on before.
    fn open(&mut self, server: &StreamServer, state: &mut State, duck: f32) -> Result<()> {
        let volume = crate::volume::heard(crate::volume::Kind::Stream, &self.user) * duck;
        let (mut worker, frames, reports) =
            Worker::watch(server, state.speaker.clone(), false, volume, self.paused)?;
        if !crate::media_fx::current().call.game {
            let _ = worker.replay_sound(false);
        }
        self.opening = None;
        self.waiting_for_gateway = false;
        self.generation = self.generation.wrapping_add(1);
        self.reconnect.clear_healthy();
        self.replay_synced = Some(stream_worker::instant_replay());
        self.worker = Some((worker, reports));
        state.reconnecting_watches.retain(|u| u != &self.user);
        if let Some(shown) = state.watching.iter_mut().find(|w| w.user == self.user) {
            shown.frames = Some(Arc::new(frames));
        }
        Ok(())
    }

    /// Stops watching on Discord, and the worker with it.
    fn stop(self, discord: &Discord, state: &mut State) {
        if self.pending_clip {
            state.report_clip_failed(
                self.user.clone(),
                crate::clock::tr(
                    "Stream stopped before the clip finished saving.",
                    "Трансляция остановилась до завершения сохранения клипа.",
                )
                .into(),
            );
        }
        discord.end_stream(&self.key);
        drop(self.worker);
        state.stream_revision = next_stream_revision();
        state.watching.retain(|w| w.user != self.user);
        state.reconnecting_watches.retain(|u| u != &self.user);
        state.watch_stats.remove(&self.user);
    }
}

enum WatchEvent {
    Opened(usize, u64, Result<StreamServer>),
    Report(usize, u64, Option<Report>),
}

async fn watch_step(watch: &mut Watch, idx: usize) -> WatchEvent {
    let generation = watch.generation;
    if let Some(opening) = watch.opening.as_mut() {
        return WatchEvent::Opened(idx, generation, opening.await);
    }
    match watch.worker.as_mut() {
        Some((_, reports)) => WatchEvent::Report(idx, generation, reports.recv().await),
        None => std::future::pending().await,
    }
}

/// Discord's answer, then the worker's reports across all active watches.
async fn watch_event(watches: &mut [Watch]) -> WatchEvent {
    match watches.len() {
        0 => std::future::pending().await,
        1 => watch_step(&mut watches[0], 0).await,
        2 => {
            let (first, rest) = watches.split_at_mut(1);
            tokio::select! {
                biased;
                e = watch_step(&mut first[0], 0) => e,
                e = watch_step(&mut rest[0], 1) => e,
            }
        }
        3 => {
            let (first, rest) = watches.split_at_mut(1);
            let (second, third) = rest.split_at_mut(1);
            tokio::select! {
                biased;
                e = watch_step(&mut first[0], 0) => e,
                e = watch_step(&mut second[0], 1) => e,
                e = watch_step(&mut third[0], 2) => e,
            }
        }
        _ => {
            let (first, rest) = watches.split_at_mut(1);
            let (second, rest2) = rest.split_at_mut(1);
            let (third, fourth) = rest2.split_at_mut(1);
            tokio::select! {
                biased;
                e = watch_step(&mut first[0], 0) => e,
                e = watch_step(&mut second[0], 1) => e,
                e = watch_step(&mut third[0], 2) => e,
                e = watch_step(&mut fourth[0], 3) => e,
            }
        }
    }
}

async fn play_pid_changed(
    play_audio_pid: &mut Option<watch::Receiver<Option<u32>>>,
) -> Option<u32> {
    let Some(receiver) = play_audio_pid.as_mut() else {
        return std::future::pending().await;
    };
    if receiver.changed().await.is_err() {
        *play_audio_pid = None;
        return std::future::pending().await;
    }
    *receiver.borrow_and_update()
}

/// A Discord voice call, from asking Discord to join until leaving. Commands
/// stay responsive throughout, as in a Matrix call.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call(
    discord: &Discord,
    guild: &str,
    channel: &str,
    state: &mut State,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    snapshots: &watch::Sender<State>,
    remembered: Option<&Path>,
    mut play_audio_pid: Option<watch::Receiver<Option<u32>>>,
) -> Result<()> {
    ensure!(
        discord_audio::AVAILABLE,
        "Discord voice has no sound on this system yet."
    );
    let mut discord_states = discord.snapshots();
    let me = discord_states.borrow().user_id.clone().unwrap_or_default();
    state.name = call_name(&discord_states.borrow(), guild, channel)
        .unwrap_or(if guild == PRIVATE {
            "Discord call"
        } else {
            "Discord voice"
        })
        .to_owned();
    snapshots.send_replace(state.clone());

    let (ended, mut endings) = mpsc::unbounded_channel();
    let hearing = Arc::new(Hearing::new(ended));
    // Dedicated voice/stream control stream, isolated from high-volume Presence updates.
    let mut live = discord.voice_live();
    let mut live_closed = false;
    let mut joining: Joining = Box::pin(async {
        let server = discord
            .join(guild, channel)
            .await
            .map_err(|error| (Step::Asking, error))?;
        connect(server, guild, channel.to_owned(), hearing.clone()).await
    });
    // Where this account is, which someone such as a bot may move it from.
    let mut channel = channel.to_owned();
    let deadline = tokio::time::sleep(Duration::from_secs(35));
    tokio::pin!(deadline);
    let joined = loop {
        tokio::select! {
            biased;
            command = commands.recv() => match command {
                None | Some(Command::Leave) => {
                    discord.leave(guild);
                    return Ok(());
                }
                // Used once the call connects.
                Some(Command::Microphone(id)) => state.microphone = Some(id),
                Some(Command::Speaker(id)) => state.speaker = Some(id),
                Some(Command::Camera(id)) => state.camera = Some(id),
                Some(Command::Devices) => { let _ = devices(state); }
                Some(command) => {
                    if apply_joining_command(state, &hearing, command) {
                        snapshots.send_replace(state.clone());
                    }
                }
            },
            () = &mut deadline => {
                tracing::warn!(kind = kind(guild), "Discord voice took too long to connect");
                discord.leave(guild);
                bail!("Discord voice took too long to connect. Try again.");
            }
            result = &mut joining => break result,
            event = live.recv(), if !live_closed => match event {
                Ok(event) => match event {
                    // Joined on another client meanwhile, which has the call now.
                    Live::VoiceElsewhere { .. } => {
                        tracing::info!("joined voice on another client while the call connected");
                        return Ok(());
                    }
                    Live::VoiceChannel { guild: moved, channel: to } if moved == guild && to != channel => {
                        channel = to;
                        moved_to(state, &discord_states.borrow(), guild, &channel);
                        snapshots.send_replace(state.clone());
                    }
                    // Someone moved this account while it connected, as a bot
                    // does from a channel that makes rooms. The connection under
                    // way would end in Discord's "session is no longer valid".
                    Live::VoiceMoved { guild: moved, server } if moved == guild => {
                        tracing::info!("Discord moved the call while it connected");
                        joining = connect(server, guild, channel.clone(), hearing.clone());
                    }
                    _ => {}
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "Discord voice event stream lagged while joining");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    live_closed = true;
                }
            },
        }
    };
    let (mut server, mut call) = match joined {
        Ok(joined) => joined,
        Err((step, error)) => {
            discord.leave(guild);
            return Err(join_failed(guild, step, error));
        }
    };
    let (played, reverse) = std::sync::mpsc::sync_channel(8);
    let reverse = std::sync::Arc::new(std::sync::Mutex::new(reverse));
    let (mut microphone, input) = live_microphone();
    let mut track = call.play(input);
    let _ = track.pause();
    let mut capture: Option<Capture> = None;
    let microphone_thread = discord_audio::MicrophoneThread::default();
    let mut filming: Option<Filming> = None;
    let mut opening: Opening = None;
    let mut cameras = Cameras::start(&call);
    let mut share: Option<Share> = None;
    let mut starting: Starting = None;
    let mut watches: Vec<Watch> = Vec::new();
    let mut focused_stream: Option<String> = None;
    // Ringing the others while they haven't come, with the ringback heard meanwhile.
    let mut ringing: Ringing = None;
    let mut ringback: Option<Ringer> = None;
    // Discord wouldn't ring them, which the call says until someone comes.
    let mut unrung = false;
    // How the shared screen last said it goes out, and when.
    let sending: Arc<std::sync::Mutex<Option<(std::time::Instant, StreamStats)>>> = Arc::default();
    let mut soundboard = Soundboard::start(discord, guild);
    let (sound_events, mut sounds) = mpsc::unbounded_channel();
    {
        let (discord, events) = (discord.clone(), sound_events.clone());
        tokio::spawn(async move {
            let _ = events.send(SoundEvent::Defaults(discord.default_sounds().await));
            let _ = events.send(SoundEvent::Favorites(discord.favorite_sounds().await));
        });
    }
    // The join sound plays once its sound has come, as the call connects,
    // with Nitro, outside stage channels, as Discord's client does; it gives
    // up after a while.
    let mut join_sound = {
        let snapshot = discord_states.borrow();
        let stage = snapshot
            .servers
            .iter()
            .filter(|server| server.id == guild)
            .flat_map(|server| server.voice_channels.iter())
            .any(|found| found.id == channel && found.stage);
        (crate::soundboard::nitro(&snapshot) && !stage)
            .then(|| std::time::Instant::now() + JOIN_SOUND_WAIT)
    };

    let result = async {
        let mut speakers = Some(open_discord_speakers(state, &played, &hearing)?);
        Chosen::write(remembered, state);
        state.can_film = cfg!(any(target_os = "linux", windows));
        state.phase = Phase::Connected;
        if !state.muted {
            match open_discord_microphone(state, &reverse, &microphone, &track, &microphone_thread) {
                Ok(opened) => {
                    capture = Some(opened);
                    state.error = None;
                }
                Err(error) => {
                    state.muted = true;
                    state.report_error(Some(error.to_string()));
                }
            }
        }
        if !state.muted || state.deafened || state.fake_deafen {
            send_self_state(discord, guild, &channel, state);
        }
        snapshots.send_replace(state.clone());
        let shared_stats = Arc::new(std::sync::RwLock::new(call.stats()));
        state.link = Some(Link::new({
            let (stats_lock, sending) = (shared_stats.clone(), sending.clone());
            move || {
                let link = stats_lock
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                let read = link.read();
                let sending = sending.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                LinkStats {
                    pings: read.pings.into(),
                    loss: read.loss,
                    privacy_code: read.privacy_code,
                    // The worker says each second while the stream is live.
                    stream: sending
                        .as_ref()
                        .filter(|(said, _)| said.elapsed() < SENDING_STALE)
                        .map(|(_, stats)| stats.clone()),
                }
            }
        }));
        let mut link = call.stats();
        if guild == PRIVATE && alone(&discord_states.borrow(), &channel, &me) {
            // Starting a DM call, rather than joining one, rings the others,
            // once Discord has the call: it rings only in one.
            let (discord, channel) = (discord.clone(), channel.to_owned());
            ringing = Some(Box::pin(async move {
                let mut states = discord.snapshots();
                let started = states.wait_for(|snapshot| {
                    snapshot.conversations.iter().any(|found| found.id == channel && found.call)
                });
                if tokio::time::timeout(Duration::from_secs(5), started).await.is_err() {
                    tracing::warn!("Discord hasn't reported the DM call; ringing anyway");
                }
                discord.ring(&channel).await
            }));
        }
        let mut ticks = tokio::time::interval(Duration::from_millis(150));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut volumes = crate::volume::changes();
        // The voice connection dropped, and the call ends when `lost` comes
        // unless Discord says it moved the call meanwhile.
        let mut dropped = false;
        let mut connected_channel = channel.clone();
        type PendingMove = (String, VoiceServer, Pin<Box<dyn Future<Output = Result<()>>>>);
        type RejoiningVoice = Option<Pin<Box<dyn Future<Output = Result<VoiceServer>>>>>;
        type ReconnectingCall<'a> = Option<Pin<Box<dyn Future<Output = Result<(VoiceServer, DiscordCall), (Step, anyhow::Error)>> + 'a>>>;
        let mut moving: Option<PendingMove> = None;
        let mut rejoining_voice: RejoiningVoice = None;
        let mut reconnecting_call: ReconnectingCall = None;
        let mut reopen_watches_after_move = false;
        let mut gateway_grace = GatewayGrace::new(discord_states.borrow().gateway_session.clone());
        let gateway_deadline = tokio::time::sleep(GATEWAY_OFFLINE_GRACE);
        tokio::pin!(gateway_deadline);
        let lost = tokio::time::sleep(MOVE_GRACE);
        tokio::pin!(lost);
        let mut last_duck: f32 = 1.0;
        hearing.bus.lock().unwrap().reset();
        let mut in_transition=false;
        let mut media_changes=crate::media_fx::changes();
        let mut previous_media=*media_changes.borrow_and_update();
        let mut desired_replay = stream_worker::instant_replay();
        loop {
            if let Some(going) = share.as_mut()
                && going.replay_synced != Some(desired_replay)
                && going.worker.set_replay_enabled(desired_replay).is_ok()
            {
                going.replay_synced = Some(desired_replay);
            }
            for watched in watches.iter_mut() {
                if watched.replay_synced != Some(desired_replay)
                    && let Some((worker, _)) = watched.worker.as_mut()
                    && worker.set_replay_enabled(desired_replay).is_ok()
                {
                    watched.replay_synced = Some(desired_replay);
                }
            }
            let talking = capture.as_ref().is_some_and(Capture::talking);
            let speaking_now = hearing.speaking();
            let duck = crate::push_to_talk::attenuation_gain(!speaking_now.is_empty());
            if (duck - last_duck).abs() > 0.005 {
                last_duck = duck;
                for w in &mut watches {
                    w.volume(last_duck);
                }
            }
            let snapshot_online = {
                let snapshot = discord_states.borrow();
                if snapshot.status == Status::Online {
                    let participants = discord_participants(
                        &snapshot,
                        &channel,
                        &me,
                        state,
                        &speaking_now,
                        talking,
                        filming.as_ref().map(|filming| &filming.feed),
                        &mut cameras,
                    );
                    cameras.ask(
                        &mut call,
                        participants.iter().filter(|person| !person.local).count(),
                    );
                    if participants != state.participants {
                        fn live(p:&Participant)->Option<&String>{p.streaming.then_some(&p.id)}
                        if !participants.iter().filter_map(live).eq(state.participants.iter().filter_map(live)) {
                            state.stream_revision=next_stream_revision();
                            for w in &mut watches {
                                if w.restore.as_ref().is_some_and(|old|!participants.iter().any(|p|&p.id==old && p.streaming)) { w.restore=None; }
                            }
                        }
                        state.participants = participants;
                        snapshots.send_replace(state.clone());
                    }
                    if rejoining_voice.is_none() && moving.is_none() && reconnecting_call.is_none() {
                        let now = std::time::Instant::now();
                        let mut changed_watches = false;
                        let mut expired_indices = Vec::new();
                        for (idx, w) in watches.iter_mut().enumerate() {
                            let still_live = streamer_still_live(state, &snapshot, &channel, &w.user);
                            if still_live {
                                w.not_live_since = None;
                            } else {
                                let absent_since = *w.not_live_since.get_or_insert(now);
                                if !gateway_grace.is_offline()
                                    && now.saturating_duration_since(absent_since)
                                        >= STREAMER_ABSENT_GRACE
                                {
                                    expired_indices.push(idx);
                                    continue;
                                }
                            }
                            if !gateway_grace.is_offline() && w.opening.is_none() && w.worker.is_none() {
                                tracing::warn!(
                                    target: "yapfast_stream",
                                    waiting_for_gateway = w.waiting_for_gateway,
                                    still_live,
                                    "recovering watched stream stranded without an active worker"
                                );
                                w.schedule_reconnect(discord, state, Duration::ZERO);
                                changed_watches = true;
                            }
                        }
                        for idx in expired_indices.into_iter().rev() {
                            tracing::warn!(
                                target: "yapfast_stream",
                                reason = "streamer_absent_grace_expired",
                                still_live = false,
                                gateway_online = true,
                                "stopping watched stream"
                            );
                            let stopped = watches.remove(idx);
                            let user = stopped.user.clone();
                            stopped.stop(discord, state);
                            if focused_stream.as_deref() == Some(&user) {
                                focused_stream = watches.first().map(|w| w.user.clone());
                            }
                            changed_watches = true;
                        }
                        if changed_watches {
                            snapshots.send_replace(state.clone());
                        }
                    }
                    true
                } else {
                    false
                }
            };
            if snapshot_online
                && let Some(groups) =
                    soundboard.groups(&discord_states.borrow(), &me, guild, &channel)
            {
                state.soundboard = groups;
                snapshots.send_replace(state.clone());
            }
            if let Some(until) = join_sound {
                let snapshot = discord_states.borrow().clone();
                let server_muted = state.participants.iter().any(|person| person.local && person.server_muted);
                let found = crate::soundboard::join_sound(&snapshot, guild).map(|join| {
                    soundboard
                        .find(&snapshot, &me, guild, &channel, &join.sound)
                        .filter(|sound| sound.guild == join.guild)
                });
                match found {
                    // None chosen, or not to be played here.
                    None => join_sound = None,
                    Some(Some(sound)) => {
                        join_sound = None;
                        if !state.deafened && !server_muted {
                            soundboard.play(discord, &hearing, &sound.id, sound.volume * crate::soundboard::gain(&snapshot));
                            let (discord, channel) = (discord.clone(), channel.clone());
                            tokio::spawn(async move {
                                if let Err(error) = discord.play_join_sound(&channel).await {
                                    tracing::warn!(error = format!("{error:#}"), "Discord didn't play the join sound");
                                }
                            });
                        }
                    }
                    Some(None) if std::time::Instant::now() > until => {
                        tracing::info!("the join sound's sound didn't come; not playing it");
                        join_sound = None;
                    }
                    Some(None) => {}
                }
            }
            // The signal icon and the encryption it says change seldom; the
            // pings themselves the UI reads only while it shows them.
            let (ping, loss, end_to_end) = link.summary();
            let quality = Quality::of(ping, loss);
            if (quality, end_to_end) != (state.link_quality, state.end_to_end) {
                state.link_quality = quality;
                state.end_to_end = end_to_end;
                snapshots.send_replace(state.clone());
            }
            if unrung && !alone(&discord_states.borrow(), &channel, &me) {
                unrung = false;
                state.warning = None;
                snapshots.send_replace(state.clone());
            }
            let calling = guild == PRIVATE
                && !state.deafened
                && alone(&discord_states.borrow(), &channel, &me)
                && state.participants.iter().any(|person| !person.connected);
            if calling != ringback.is_some() {
                ringback = calling
                    .then(|| Ringer::start(Tone::Outgoing, state.speaker.as_deref()))
                    .and_then(|started| started.inspect_err(|error| tracing::warn!(%error, "could not play the ringback")).ok());
            }
            let transition=moving.is_some() || rejoining_voice.is_some() || reconnecting_call.is_some() || gateway_grace.is_offline();
            let prefs=crate::media_fx::current();
            let authorized=if guild==PRIVATE {true} else {
                let snapshot=discord_states.borrow();
                snapshot.servers.iter().find(|s|s.id==guild).is_some_and(|server|{
                    server.voice_channels.iter().find(|c|c.id==channel).is_some_and(|room|
                        server.channel_permissions(room,&me,&server.marks.roles)&yapfast_discord::ready::permission::SPEAK!=0)
                })
            };
            let allowed=authorized && !transition && !state.muted && !state.deafened && capture.is_some()
                && !state.participants.iter().any(|p|p.local && (p.server_muted || p.server_deafened));
            {
                let mut bus=hearing.bus.lock().unwrap();
                if transition!=in_transition {bus.reset(); microphone.clear();in_transition=transition;}
                bus.configure(prefs,allowed,desired_replay && !transition && (share.is_some() || watches.iter().any(|w|w.worker.is_some())));
                if bus.status.relay!=0 && !state.participants.iter().any(|p| !p.local && p.connected && p.person.parse::<u64>().ok()==Some(bus.status.relay)){
                    bus.act(crate::media_fx::Action::Relay(0));
                }
                let feedback=std::mem::take(&mut bus.feedback);
                if feedback {
                    state.report_error(Some(crate::clock::tr("Voice Echo stopped to prevent feedback.","Повтор голоса остановлен из-за обратной связи.").into()));
                }
                if state.media!=bus.status || feedback {
                    state.media=bus.status;
                    snapshots.send_replace(state.clone());
                }
            }
            tokio::select! {
                command = commands.recv() => {
                    match command {
                        None | Some(Command::Leave) => break,
                        Some(Command::Join(_)) => state.report_error(Some("Leave your current voice channel before joining another.".into())),
                        Some(Command::Media(session,action)) => {
                            use crate::media_fx::Action;
                            if session!=state.media.session || transition {continue;}
                            if let Action::Relay(id)=action && id!=0 && !state.participants.iter().any(|p|
                                !p.local && p.connected && p.person.parse::<u64>().ok()==Some(id)) {continue;}
                            let mut bus=hearing.bus.lock().unwrap();
                            if matches!(action,Action::Censor(_)|Action::Bypass){microphone.clear();}
                            bus.act(action);
                        }
                        Some(Command::Mute(true)) => {
                            capture = None;
                            state.muted = true;
                            if state.deafened {
                                state.muted_before_deafen = true;
                            }
                        }
                        Some(Command::Mute(false)) => {
                            // Unmuting while deafened means wanting to talk, which needs hearing too.
                            if state.deafened {
                                state.deafened = false;
                                hearing.set_deafened(false);
                            }
                            state.muted_before_deafen = false;
                            if capture.is_some() {
                                state.muted = false;
                                state.error = None;
                            } else {
                                match open_discord_microphone(state, &reverse, &microphone, &track, &microphone_thread) {
                                    Ok(opened) => {
                                        capture = Some(opened);
                                        state.muted = false;
                                        state.error = None;
                                    }
                                    Err(error) => {
                                        state.muted = true;
                                        state.report_error(Some(error.to_string()));
                                    }
                                }
                            }
                        }
                        Some(Command::Deafen(deafened)) => {
                            if deafened {
                                capture = None;
                            }
                            let should_unmute = apply_deafen_command(state, &hearing, deafened);
                            if should_unmute {
                                if capture.is_some() {
                                    state.muted = false;
                                    state.error = None;
                                } else {
                                    match open_discord_microphone(state, &reverse, &microphone, &track, &microphone_thread) {
                                        Ok(opened) => {
                                            capture = Some(opened);
                                            state.muted = false;
                                            state.error = None;
                                        }
                                        Err(error) => {
                                            state.muted = true;
                                            state.report_error(Some(error.to_string()));
                                        }
                                    }
                                }
                            }
                        }
                        Some(Command::DeafenOnJoin { muted_before }) => {
                            capture = None;
                            state.muted_before_deafen = muted_before;
                            state.fake_deafen = false;
                            state.muted = true;
                            state.deafened = true;
                            hearing.set_deafened(true);
                        }
                        Some(Command::FakeDeafen(enabled)) => {
                            apply_fake_deafen_command(state, &hearing, enabled);
                        }
                        Some(Command::HideStreamPreview(hide)) => {
                            stream_worker::set_hide_stream_preview(hide);
                            if let Some(going) = share.as_mut() {
                                if hide
                                    && let Some(task) = going.preview.take()
                                {
                                    task.abort();
                                }
                                let _ = going.worker.hide_preview(hide);
                            }
                        }
                        Some(Command::SetInstantReplay(enabled)) => {
                            desired_replay = enabled;
                            stream_worker::set_instant_replay(enabled);
                            if let Some(going) = share.as_mut() {
                                match going.worker.set_replay_enabled(enabled) {
                                    Ok(()) => going.replay_synced = Some(enabled),
                                    Err(err) => {
                                        going.replay_synced = None;
                                        tracing::warn!(%err, "could not sync instant replay to share worker");
                                    }
                                }
                            }
                            for watched in watches.iter_mut() {
                                if let Some((worker, _)) = watched.worker.as_mut() {
                                    match worker.set_replay_enabled(enabled) {
                                        Ok(()) => watched.replay_synced = Some(enabled),
                                        Err(err) => {
                                            watched.replay_synced = None;
                                            tracing::warn!(%err, "could not sync instant replay to watch worker");
                                        }
                                    }
                                }
                            }
                        }
                        Some(Command::Devices) => { let _ = devices(state); }
                        Some(Command::Microphone(id)) => {
                            hearing.bus.lock().unwrap().stop();
                            microphone.clear();
                            state.microphone = Some(id);
                            Chosen::write(remembered, state);
                            if capture.take().is_some() {
                                match open_discord_microphone(state, &reverse, &microphone, &track, &microphone_thread) {
                                    Ok(opened) => capture = Some(opened),
                                    Err(_) => {
                                        state.muted = true;
                                        state.report_error(Some("Could not switch microphone. Refresh devices and choose another.".into()));
                                    }
                                }
                            }
                        }
                        Some(Command::Speaker(id)) => {
                            hearing.bus.lock().unwrap().stop();
                            microphone.clear();
                            state.speaker = Some(id);
                            Chosen::write(remembered, state);
                            if let Some(old) = speakers.as_ref() {
                                old.stop();
                            }
                            hearing.set_output(None);
                            speakers = None;
                            match open_discord_speakers(state, &played, &hearing) {
                                Ok(opened) => speakers = Some(opened),
                                Err(_) => state.report_error(Some("Could not switch speakers. Refresh devices and choose another.".into())),
                            }
                        }
                        Some(Command::Camera(id)) => {
                            let same = state.camera.as_deref() == Some(id.as_str())
                                || filming
                                    .as_ref()
                                    .is_some_and(|filming| filming.active_id() == Some(id.as_str()));
                            if state.camera.as_deref() != Some(id.as_str()) {
                                state.camera = Some(id.clone());
                                Chosen::write(remembered, state);
                            }
                            if !same
                                && let Some(filming) = &mut filming
                            {
                                drop(opening.take());
                                opening = Some(Box::pin(filming.open(Some(&id))));
                                state.camera_phase = CameraPhase::Starting;
                                state.error = None;
                            }
                        }
                        Some(Command::Video(true)) => {
                            if filming.is_none() {
                                let started = filming.insert(Filming::start(&mut call));
                                opening = Some(Box::pin(started.open(state.camera.as_deref())));
                                state.camera_phase = CameraPhase::Starting;
                                state.error = None;
                            }
                        }
                        Some(Command::Video(false)) => {
                            opening = None;
                            if let Some(stopped) = filming.take() {
                                stopped.stop(&mut call);
                                crate::voice::trim_after_call();
                            }
                            state.camera_phase = CameraPhase::Off;
                        }
                        Some(Command::GoLive(quality)) => {
                            if share.is_none() {
                                state.quality = quality;
                                Chosen::write(remembered, state);
                                let pid = play_audio_pid.as_ref().and_then(|rx| *rx.borrow());
                                match Share::start(state, quality, pid) {
                                    Ok(started) => {
                                        share = Some(started);
                                        state.error = None;
                                    }
                                    Err(error) => state.report_error(Some(format!("{error:#}"))),
                                }
                            }
                        }
                        // Not while the first dialog is open, which would open another.
                        Some(Command::SwitchLive) => {
                            let choosing = state.sharing.as_ref().is_none_or(|sharing| sharing.phase == SharePhase::Choosing);
                            if let Some(going) = share.as_mut()
                                && !choosing
                                && let Err(error) = going.worker.switch(stream_worker::Source::Screen)
                            {
                                tracing::warn!(error = format!("{error:#}"), "could not switch what's shared");
                            }
                        }
                        Some(Command::StopLive) => {
                            starting = None;
                            if let Some(stopped) = share.take() {
                                stopped.stop(discord, state);
                            }
                            clear_stopped_share_error(state);
                        }
                        Some(Command::Watch(user)) => {
                            let is_watching = watches.iter().any(|w| w.user == user);
                            if user != me {
                                if is_watching {
                                    focused_stream = Some(user.clone());
                                } else {
                                    // Replace the currently focused watched stream
                                    if let Some(focused) = focused_stream.take() {
                                        if let Some(pos) = watches.iter().position(|w| w.user == focused) {
                                            let stopped = watches.remove(pos);
                                            stopped.stop(discord, state);
                                        }
                                    } else if watches.len() >= MAX_STREAMS {
                                        let stopped = watches.remove(0);
                                        stopped.stop(discord, state);
                                    }
                                    state.error = None;
                                    tracing::info!(target: "yapfast_stream", "watch requested");
                                    let watch = Watch::start(discord, guild, &channel, &user, state);
                                    focused_stream = Some(user.clone());
                                    watches.push(watch);
                                }
                            }
                        }
                        Some(Command::AddStream(request)) => {
                            if request.user == me {
                                continue;
                            }
                            if state.room.as_deref() != Some(request.room.as_str()) {
                                continue;
                            }
                            if request.replace.is_none()
                                && (watches.iter().any(|w| w.user == request.user)
                                    || state.watching.iter().any(|w| w.user == request.user))
                            {
                                continue;
                            }
                            if watches.len() != state.watching.len()
                                || !watches
                                    .iter()
                                    .all(|w| state.watching.iter().any(|s| s.user == w.user))
                            {
                                tracing::warn!(
                                    target: "yapfast_stream",
                                    watches = watches.len(),
                                    state_watching = state.watching.len(),
                                    "add stream ignored due to watch list desync"
                                );
                                state.report_error(Some(
                                    crate::clock::tr(
                                        "Stream list is updating. Try again.",
                                        "Список стримов обновляется. Попробуйте ещё раз.",
                                    )
                                    .into(),
                                ));
                                snapshots.send_replace(state.clone());
                                continue;
                            }
                            if request.valid(state) {
                                if let Some(old) = &request.replace {
                                    let Some(pos) = watches.iter().position(|w| &w.user == old)
                                    else {
                                        state.report_error(Some(
                                            crate::clock::tr(
                                                "The stream list changed — try adding the stream again.",
                                                "Список стримов изменился — попробуйте добавить стрим снова.",
                                            )
                                            .into(),
                                        ));
                                        snapshots.send_replace(state.clone());
                                        continue;
                                    };
                                    watches.remove(pos).stop(discord, state);
                                }
                                state.error = None;
                                let mut watch =
                                    Watch::start(discord, guild, &channel, &request.user, state);
                                if request.replace.is_some() || watches.is_empty() {
                                    focused_stream = Some(request.user);
                                }
                                watch.restore = request.replace;
                                watches.push(watch);
                            } else {
                                let msg = if request.replace.is_some() {
                                    crate::clock::tr(
                                        "The stream list changed — try adding the stream again.",
                                        "Список стримов изменился — попробуйте добавить стрим снова.",
                                    )
                                } else if state.watching.len() >= MAX_STREAMS {
                                    crate::clock::tr(
                                        "Maximum of 4 remote streams reached. Choose one to replace.",
                                        "Достигнут лимит из 4 чужих стримов. Выберите, какой заменить.",
                                    )
                                } else {
                                    crate::clock::tr(
                                        "That stream is no longer available.",
                                        "Эта трансляция больше недоступна.",
                                    )
                                };
                                tracing::warn!(
                                    target: "yapfast_stream",
                                    watching = state.watching.len(),
                                    replace = request.replace.is_some(),
                                    "add stream rejected"
                                );
                                state.report_error(Some(msg.into()));
                                snapshots.send_replace(state.clone());
                            }
                        }
                        Some(Command::StopWatching(target)) => {
                            match target {
                                Some(user) => {
                                    if let Some(pos) = watches.iter().position(|w| w.user == user) {
                                        let stopped = watches.remove(pos);
                                        stopped.stop(discord, state);
                                        if focused_stream.as_deref() == Some(&user) {
                                            focused_stream = watches.first().map(|w| w.user.clone());
                                        }
                                    }
                                }
                                None => {
                                    if let Some(focused) = focused_stream.take() {
                                        if let Some(pos) = watches.iter().position(|w| w.user == focused) {
                                            let stopped = watches.remove(pos);
                                            stopped.stop(discord, state);
                                            focused_stream = watches.first().map(|w| w.user.clone());
                                        }
                                    } else if !watches.is_empty() {
                                        let stopped = watches.remove(0);
                                        stopped.stop(discord, state);
                                    }
                                }
                            }
                        }
                        Some(Command::FocusStream(target)) => {
                            focused_stream = target;
                        }
                        Some(Command::SaveClip { user, path, at, session, revision }) => {
                            if session!=state.media.session || revision!=state.stream_revision || transition {
                                state.report_clip_failed(user,crate::clock::tr("Stream changed before saving.","Стрим изменился до сохранения.").into());
                                snapshots.send_replace(state.clone());
                                continue;
                            }
                            let target = if user == "__local__" || (!me.is_empty() && user == me) {
                                "__local__".to_owned()
                            } else {
                                user.clone()
                            };
                            if !desired_replay {
                                state.report_clip_failed(
                                    target,
                                    crate::clock::tr(
                                        "Enable the Stream Clips plugin in Settings → Plugins first.",
                                        "Сначала включите плагин Stream Clips в Настройки → Плагины.",
                                    )
                                    .into(),
                                );
                                snapshots.send_replace(state.clone());
                                continue;
                            }
                            if target.is_empty() {
                                state.report_clip_failed(
                                    String::new(),
                                    crate::clock::tr(
                                        "Select a stream before saving a clip.",
                                        "Выберите стрим перед сохранением клипа.",
                                    )
                                    .into(),
                                );
                                snapshots.send_replace(state.clone());
                                continue;
                            }
                            if (target=="__local__" && share.as_ref().is_some_and(|s|s.pending_clip))
                                || watches.iter().any(|w|w.user==target && w.pending_clip) {
                                state.report_clip_failed(target,crate::clock::tr(
                                    "Already saving a clip — wait a moment.","Клип уже сохраняется — подождите секунду.").into());
                                snapshots.send_replace(state.clone());
                                continue;
                            }
                            let audio=hearing.bus.lock().unwrap().history.snapshot(at);
                            let result = if target == "__local__" {
                                if let Some(going) = share.as_mut() {
                                    if going.replay_synced != Some(true) {
                                        if let Err(err) = going.worker.set_replay_enabled(true) {
                                            Some(Err(err))
                                        } else {
                                            going.replay_synced = Some(true);
                                            let res = going.worker.save_conversation(path,audio);
                                            if res.is_ok() {
                                                going.pending_clip = true;
                                            }
                                            Some(res)
                                        }
                                    } else {
                                        let res = going.worker.save_conversation(path,audio);
                                        if res.is_ok() {
                                            going.pending_clip = true;
                                        }
                                        Some(res)
                                    }
                                } else {
                                    None
                                }
                            } else if let Some(idx) = watches.iter().position(|w| w.user == target) {
                                let w = &mut watches[idx];
                                let need_sync = w.replay_synced != Some(true);
                                let Some((worker, _)) = w.worker.as_mut() else {
                                    state.report_clip_failed(
                                        target,
                                        crate::clock::tr(
                                            "Stream isn't ready to save a clip yet.",
                                            "Стрим ещё не готов для сохранения клипа.",
                                        )
                                        .into(),
                                    );
                                    snapshots.send_replace(state.clone());
                                    continue;
                                };
                                let (synced, res) = if need_sync {
                                    if let Err(err) = worker.set_replay_enabled(true) {
                                        (false, Err(err))
                                    } else {
                                        (true, worker.save_conversation(path,audio))
                                    }
                                } else {
                                    (true, worker.save_conversation(path,audio))
                                };
                                if synced {
                                    w.replay_synced = Some(true);
                                }
                                if res.is_ok() {
                                    w.pending_clip = true;
                                }
                                Some(res)
                            } else {
                                None
                            };
                            match result {
                                Some(Ok(())) => {}
                                Some(Err(error)) => {
                                    state.report_clip_failed(target, format!("{error:#}"));
                                    snapshots.send_replace(state.clone());
                                }
                                None => {
                                    state.report_clip_failed(
                                        target,
                                        crate::clock::tr(
                                            "Stream isn't ready to save a clip yet.",
                                            "Стрим ещё не готов для сохранения клипа.",
                                        )
                                        .into(),
                                    );
                                    snapshots.send_replace(state.clone());
                                }
                            }
                            continue;
                        }
                        // Played here at once, as Discord's client does,
                        // which leaves out the effect Discord sends back.
                        Some(Command::Soundboard(id)) => {
                            let server_muted = state.participants.iter().any(|person| person.local && person.server_muted);
                            let found = soundboard.find(&discord_states.borrow(), &me, guild, &channel, &id);
                            if let Some(sound) = found.filter(|_| !state.deafened && !server_muted) {
                                let gain = crate::soundboard::gain(&discord_states.borrow());
                                soundboard.play(discord, &hearing, &sound.id, sound.volume * gain);
                                let (discord, channel, events) = (discord.clone(), channel.clone(), sound_events.clone());
                                tokio::spawn(async move {
                                    if let Err(error) = discord.send_sound(&channel, &sound).await {
                                        tracing::warn!(error = format!("{error:#}"), "Discord didn't play a soundboard sound");
                                        let _ = events.send(SoundEvent::Refused(format!("Discord didn't play {}: {error}", sound.name)));
                                    }
                                });
                            }
                            continue;
                        }
                        // Heard here only; Discord never hears of it.
                        Some(Command::PreviewSound(id)) => {
                            let snapshot = discord_states.borrow().clone();
                            if let Some(sound) = soundboard.find(&snapshot, &me, guild, &channel, &id) {
                                soundboard.play(discord, &hearing, &sound.id, sound.volume * crate::soundboard::gain(&snapshot));
                            }
                            continue;
                        }
                        Some(Command::FavoriteSound(id, favorite)) => {
                            if let Some(favorites) = soundboard.favorite(&id, favorite) {
                                let (discord, events) = (discord.clone(), sound_events.clone());
                                tokio::spawn(async move {
                                    if let Err(error) = discord.set_favorite_sounds(&favorites).await {
                                        tracing::warn!(error = format!("{error:#}"), "could not change the favourite sounds");
                                        let _ = events.send(SoundEvent::Refused(format!("Couldn't change your favorite sounds: {error}")));
                                    }
                                });
                            }
                            continue;
                        }
                        Some(Command::LeaveStale) => {}
                    }
                    send_self_state(discord, guild, &channel, state);
                    snapshots.send_replace(state.clone());
                }
                result = camera::opened(&mut opening) => {
                    opening = None;
                    match (result, filming.as_mut()) {
                        (Ok(camera), Some(going)) => {
                            going.opened(camera);
                            state.camera_phase = CameraPhase::On;
                        }
                        (Ok(_), None) => {}
                        (Err(error), _) => {
                            if let Some(stopped) = filming.take() {
                                stopped.stop(&mut call);
                            }
                            state.camera_phase = CameraPhase::Off;
                            state.report_error(Some(error.to_string()));
                        }
                    }
                    send_self_state(discord, guild, &channel, state);
                    snapshots.send_replace(state.clone());
                }
                report = next_report(&mut share) => {
                    match report {
                        Some(Report::Ready) => {
                            if let Some(sharing) = &state.sharing {
                                sharing.frames.unlink();
                            }
                        }
                        Some(Report::Sharing { .. }) => {
                            if let Some(sharing) = state.sharing.as_mut()
                                && sharing.phase == SharePhase::Choosing
                            {
                                sharing.phase = SharePhase::Starting;
                                if let Some(going) = share.as_mut() {
                                    going.key = Some(stream::key(guild, &channel, &me));
                                }
                                let (discord, guild, channel) = (discord.clone(), guild.to_owned(), channel.to_owned());
                                starting = Some(Box::pin(async move { discord.go_live(&guild, &channel).await }));
                            }
                        }
                        Some(Report::Streaming) => {
                            if let Some(going) = share.as_mut() {
                                going.reconnect.mark_healthy(std::time::Instant::now());
                            }
                            if let Some(sharing) = state.sharing.as_mut() {
                                sharing.phase = SharePhase::Live;
                            }
                        }
                        Some(Report::ShareReconnecting) => {
                            if let Some(going) = share.as_mut() {
                                going.reconnect.clear_healthy();
                            }
                            if let Some(sharing) = state.sharing.as_mut()
                                && sharing.phase == SharePhase::Live
                            {
                                sharing.phase = SharePhase::Reconnecting;
                            }
                        }
                        Some(Report::ReconnectShare { reason }) => {
                            if starting.is_none() {
                                if let Some(delay) = share.as_mut().and_then(Share::allow_reconnect) {
                                    if let Some(sharing) = state.sharing.as_mut()
                                        && sharing.phase == SharePhase::Live
                                    {
                                        sharing.phase = SharePhase::Reconnecting;
                                    }
                                    tracing::warn!(target: "yapfast_stream", delay_ms = delay.as_millis() as u64, "reopening outgoing stream connection");
                                    let (discord, guild, channel) =
                                        (discord.clone(), guild.to_owned(), channel.to_owned());
                                    starting = Some(Box::pin(async move {
                                        tokio::time::sleep(delay).await;
                                        discord.go_live(&guild, &channel).await
                                    }));
                                } else if let Some(stopped) = share.take() {
                                    stopped.stop(discord, state);
                                    state.report_error(Some(format!("Lost the stream connection: {reason}")));
                                }
                            }
                        }
                        Some(Report::Preview { thumbnail }) => {
                            if let Some(going) = share.as_mut() {
                                going.show_preview(discord, thumbnail);
                            }
                        }
                        // For the call's details, which read it when they
                        // show; nothing else changed.
                        Some(Report::Sending(stats)) => {
                            *sending.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                                Some((std::time::Instant::now(), stats));
                            continue;
                        }
                        Some(Report::ClipSaved { path, duration_ms }) => {
                            if let Some(going) = share.as_mut() {
                                going.pending_clip = false;
                            }
                            state.report_clip_saved("__local__".into(), path, duration_ms);
                        }
                        Some(Report::ClipFailed { error }) => {
                            if let Some(going) = share.as_mut() {
                                going.pending_clip = false;
                            }
                            state.report_clip_failed("__local__".into(), error);
                        }
                        // Only a video's or watch worker reports these.
                        Some(
                            Report::Opened { .. }
                            | Report::Needs { .. }
                            | Report::Finished
                            | Report::Screen { .. }
                            | Report::WatchReconnecting
                            | Report::ReconnectWatch { .. }
                            | Report::Watching(_)
                            | Report::NetworkStatus(_),
                        ) => {}
                        Some(Report::Ended { error }) => {
                            if let Some(stopped) = share.take() {
                                stopped.stop(discord, state);
                            }
                            starting = None;
                            state.report_error(error);
                        }
                        // The reports end with Ended, so this is a worker gone quietly.
                        None => {
                            if let Some(stopped) = share.take() {
                                stopped.stop(discord, state);
                            }
                            starting = None;
                        }
                    }
                    snapshots.send_replace(state.clone());
                }
                result = started(&mut starting) => {
                    starting = None;
                    match result {
                        // The worker sends the video there, then reports it streaming.
                        Ok(server) => {
                            if let Some(going) = share.as_mut()
                                && let Err(error) = going.worker.send(&server)
                                && let Some(stopped) = share.take()
                            {
                                stopped.stop(discord, state);
                                state.report_error(Some(error.to_string()));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = format!("{error:#}"), kind = kind(guild), "could not open the stream connection");
                            let was_live = state.sharing.as_ref().is_some_and(|sharing| {
                                matches!(sharing.phase, SharePhase::Live | SharePhase::Reconnecting)
                            });
                            if was_live
                                && let Some(delay) = share.as_mut().and_then(Share::allow_reconnect)
                            {
                                let (discord, guild, channel) =
                                    (discord.clone(), guild.to_owned(), channel.to_owned());
                                starting = Some(Box::pin(async move {
                                    tokio::time::sleep(delay).await;
                                    discord.go_live(&guild, &channel).await
                                }));
                            } else {
                                if let Some(stopped) = share.take() {
                                    stopped.stop(discord, state);
                                }
                                state.report_error(Some(error.to_string()));
                            }
                        }
                    }
                    snapshots.send_replace(state.clone());
                }
                result = rung(&mut ringing) => {
                    ringing = None;
                    let warning = match result {
                        Ok(true) => None,
                        Ok(false) => Some(format!(
                            "Discord doesn't let you ring {}. They'll see the call when they open the DM.",
                            state.name
                        )),
                        Err(error) => {
                            tracing::warn!(error = format!("{error:#}"), "could not ring the DM call");
                            Some(format!("Discord didn't ring them: {error}"))
                        }
                    };
                    if warning.is_some() && alone(&discord_states.borrow(), &channel, &me) {
                        unrung = true;
                        state.warning = warning;
                        snapshots.send_replace(state.clone());
                    }
                }
                Some(event) = sounds.recv() => {
                    match event {
                        SoundEvent::Defaults(Ok(defaults)) => soundboard.set_defaults(defaults),
                        SoundEvent::Defaults(Err(error)) => {
                            tracing::warn!(error = format!("{error:#}"), "could not list Discord's soundboard sounds");
                        }
                        SoundEvent::Favorites(Ok(favorites)) => soundboard.set_favorites(favorites),
                        SoundEvent::Favorites(Err(error)) => {
                            tracing::warn!(error = format!("{error:#}"), "could not read the favourite sounds");
                        }
                        SoundEvent::Refused(error) => {
                            state.report_error(Some(error));
                            snapshots.send_replace(state.clone());
                        }
                    }
                }
                () = crate::media_fx::status_notify().notified() => {}
                Ok(()) = media_changes.changed() => {
                    let prefs=*media_changes.borrow_and_update();
                    let previous=std::mem::replace(&mut previous_media,prefs);
                    if prefs.call.game!=previous.call.game {
                        for worker in share.iter_mut().map(|s|&mut s.worker)
                            .chain(watches.iter_mut().filter_map(|w|Some(&mut w.worker.as_mut()?.0))){
                            if let Err(error)=worker.replay_sound(prefs.call.game) {
                                state.report_error(Some(format!("{error:#}")));
                            }
                        }
                    }
                    if prefs.video!=previous.video && let Some(going)=share.as_mut()
                        && let Err(error)=going.worker.set_effects(prefs.video) {
                        state.report_error(Some(format!("{error:#}")));
                    }
                }
                Ok(()) = volumes.changed() => {
                    for w in &mut watches {
                        w.volume(last_duck);
                    }
                }
                pid = play_pid_changed(&mut play_audio_pid) => {
                    if let Some(going) = share.as_mut()
                        && let Err(error) = going.worker.include_audio_pid(pid)
                    {
                        tracing::warn!(error = format!("{error:#}"), "could not update internal player stream sound");
                    }
                    continue;
                }
                event = watch_event(&mut watches) => {
                    let mut stop_idx: Option<(usize, Option<String>, &'static str, bool)> = None;
                    let gateway_online = !gateway_grace.is_offline()
                        && rejoining_voice.is_none()
                        && moving.is_none()
                        && reconnecting_call.is_none()
                        && discord_states.borrow().status == Status::Online;
                    let reconnect_if_live = |watch: &mut Watch,
                                             state: &mut State,
                                             is_freeze: bool,
                                             permanent_end: bool,
                                             stop_reason: &'static str,
                                             error: Option<String>,
                                             stop_idx: &mut Option<(usize, Option<String>, &'static str, bool)>,
                                             idx: usize| {
                        let still_live = streamer_still_live(
                            state,
                            &discord_states.borrow(),
                            &channel,
                            &watch.user,
                        );
                        match decide_watch_recovery(
                            gateway_online,
                            permanent_end,
                            still_live,
                            &mut watch.not_live_since,
                            &mut watch.reconnect,
                            is_freeze,
                            std::time::Instant::now(),
                        ) {
                            WatchRecovery::ParkForGateway => {
                                tracing::info!(
                                    target: "yapfast_stream",
                                    "parking watched stream until Discord gateway recovers"
                                );
                                watch.park_for_gateway(state);
                            }
                            WatchRecovery::Reconnect(delay) => {
                                tracing::warn!(
                                    target: "yapfast_stream",
                                    delay_ms = delay.as_millis() as u64,
                                    is_freeze,
                                    still_live,
                                    "reconnecting watched stream"
                                );
                                watch.schedule_reconnect(discord, state, delay);
                            }
                            WatchRecovery::Stop => {
                                *stop_idx = Some((idx, error, stop_reason, still_live));
                            }
                        }
                    };
                    match event {
                        WatchEvent::Opened(idx, generation, Ok(server)) => {
                            if idx < watches.len()
                                && watches[idx].generation == generation
                                && let Err(error) = watches[idx].open(&server, state, last_duck)
                            {
                                tracing::warn!(error = format!("{error:#}"), "could not watch the stream");
                                reconnect_if_live(
                                    &mut watches[idx],
                                    state,
                                    false,
                                    false,
                                    "open_worker_failed",
                                    Some(format!("{error:#}")),
                                    &mut stop_idx,
                                    idx,
                                );
                            }
                        }
                        WatchEvent::Opened(idx, generation, Err(error)) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                let message = error.to_string();
                                let permanent = is_permanent_watch_open_error(&message);
                                tracing::warn!(error = format!("{error:#}"), kind = kind(guild), "could not watch the stream");
                                reconnect_if_live(
                                    &mut watches[idx],
                                    state,
                                    false,
                                    permanent,
                                    if permanent { "permanent_open_error" } else { "open_failed" },
                                    Some(message),
                                    &mut stop_idx,
                                    idx,
                                );
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::Ready)) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                let user = &watches[idx].user;
                                if let Some(watching) = state.watching.iter().find(|w| &w.user == user)
                                    && let Some(frames) = watching.frames.as_ref()
                                {
                                    frames.unlink();
                                }
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::Streaming)) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                watches[idx].reconnect.mark_healthy(std::time::Instant::now());
                                watches[idx].not_live_since = None;
                                watches[idx].restore=None;
                                let user = watches[idx].user.clone();
                                state.reconnecting_watches.retain(|u| u != &user);
                                if let Some(watching) = state.watching.iter_mut().find(|w| w.user == user) {
                                    watching.opening = false;
                                }
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::Watching(stats))) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                let user = watches[idx].user.clone();
                                state.watch_stats.insert(user, stats);
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::WatchReconnecting)) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                watches[idx].reconnect.clear_healthy();
                                let user = watches[idx].user.clone();
                                state.watch_stats.remove(&user);
                                if !state.reconnecting_watches.iter().any(|u| u == &user) {
                                    state.reconnecting_watches.push(user.clone());
                                }
                                if let Some(watching) = state.watching.iter_mut().find(|w| w.user == user) {
                                    watching.opening = true;
                                }
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::ReconnectWatch { reason })) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                let is_freeze = reason.contains("stalled");
                                reconnect_if_live(
                                    &mut watches[idx],
                                    state,
                                    is_freeze,
                                    false,
                                    if is_freeze { "worker_stalled" } else { "worker_reconnect_requested" },
                                    Some(format!("Lost the stream: {reason}")),
                                    &mut stop_idx,
                                    idx,
                                );
                            }
                        }
                        WatchEvent::Report(
                            idx,
                            generation,
                            Some(Report::ClipSaved { path, duration_ms }),
                        ) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                watches[idx].pending_clip = false;
                                let target = watches[idx].user.clone();
                                state.report_clip_saved(target, path, duration_ms);
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::ClipFailed { error })) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                watches[idx].pending_clip = false;
                                let target = watches[idx].user.clone();
                                state.report_clip_failed(target, error);
                            }
                        }
                        WatchEvent::Report(idx, generation, Some(Report::Ended { error })) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                reconnect_if_live(
                                    &mut watches[idx],
                                    state,
                                    false,
                                    false,
                                    "worker_ended",
                                    error,
                                    &mut stop_idx,
                                    idx,
                                );
                            }
                        }
                        WatchEvent::Report(_, _, Some(
                            Report::Sharing { .. }
                            | Report::Sending(_)
                            | Report::ShareReconnecting
                            | Report::ReconnectShare { .. }
                            | Report::Preview { .. }
                            | Report::Opened { .. }
                            | Report::Needs { .. }
                            | Report::Finished
                            | Report::Screen { .. }
                            | Report::NetworkStatus(_),
                        )) => {}
                        WatchEvent::Report(idx, generation, None) => {
                            if idx < watches.len() && watches[idx].generation == generation {
                                reconnect_if_live(
                                    &mut watches[idx],
                                    state,
                                    false,
                                    false,
                                    "worker_channel_closed",
                                    None,
                                    &mut stop_idx,
                                    idx,
                                );
                            }
                        }
                    }
                    if let Some((idx, error, reason, still_live)) = stop_idx
                        && idx < watches.len()
                    {
                        tracing::warn!(
                            target: "yapfast_stream",
                            reason,
                            still_live,
                            gateway_online,
                            "stopping watched stream"
                        );
                        let mut stopped = watches.remove(idx);
                        let user = stopped.user.clone();
                        let restore=stopped.restore.take().filter(|old| !watches.iter().any(|w|&w.user==old) && state.participants.iter().any(|p|p.streaming && &p.id==old));
                        stopped.stop(discord, state);
                        if let Some(old)=restore {
                            watches.push(Watch::start(discord,guild,&channel,&old,state));
                            if focused_stream.as_ref()==Some(&user){focused_stream=Some(old);}
                            state.report_error(Some(crate::clock::tr("Replacement failed. Reopening the previous stream.","Замена не удалась. Повторно открываем прежнюю трансляцию.").into()));
                        } else if focused_stream.as_deref() == Some(&user) {
                            focused_stream = watches.first().map(|w| w.user.clone());
                        }
                        if let Some(err) = watch_stop_error(error, still_live) {
                            state.report_error(Some(err));
                        }
                    }
                    snapshots.send_replace(state.clone());
                }
                event = live.recv(), if !live_closed => match event {
                    Ok(event) => match event {
                        Live::SoundboardSounds { guild, sounds } => soundboard.set_server(guild, sounds),
                        Live::SoundboardSound(sound) => soundboard.changed(sound),
                        Live::SoundboardSoundDeleted { guild, sound } => soundboard.deleted(&guild, &sound),
                        Live::FavoriteSounds(favorites) => soundboard.set_favorites(favorites),
                        // Someone else played a sound here, unless muted for
                        // the soundboard; this account's own played as it was
                        // sent.
                        Live::SoundPlayed(played) => {
                            if played.channel == channel
                                && played.user != me
                                && !state.deafened
                                && !crate::volume::soundboard_muted(&played.user)
                            {
                                let gain = crate::soundboard::gain(&discord_states.borrow());
                                soundboard.play(discord, &hearing, &played.sound, played.volume * gain);
                            }
                        }
                        // Joined on another client, which takes the call over, as
                        // in Discord. Leaving below sends nothing then.
                        Live::VoiceElsewhere { .. } => {
                            tracing::info!("joined voice on another client; ending the call here");
                            break;
                        }
                        // Moderator kicked this session from the voice channel (channel_id: null).
                        Live::VoiceDisconnected { guild: left }
                            if left == guild && rejoining_voice.is_none() =>
                        {
                            tracing::info!(
                                "disconnected from voice channel by server; ending the call immediately"
                            );
                            break;
                        }
                        Live::GatewayResumed => {
                            tracing::info!("Discord gateway resumed during voice call");
                            let mut resumed_any = false;
                            for w in &mut watches {
                                if w.waiting_for_gateway {
                                    w.schedule_reconnect(discord, state, Duration::ZERO);
                                    resumed_any = true;
                                }
                            }
                            if (dropped || call.is_ended())
                                && moving.is_none()
                                && rejoining_voice.is_none()
                                && reconnecting_call.is_none()
                            {
                                let (discord, guild, channel) =
                                    (discord.clone(), guild.to_owned(), channel.clone());
                                rejoining_voice = Some(Box::pin(async move {
                                    discord.join(&guild, &channel).await
                                }));
                            }
                            if resumed_any {
                                snapshots.send_replace(state.clone());
                            }
                        }
                        // Who watches this account's stream, or the one it watches.
                        Live::StreamUpdated { stream_key, viewers, paused } => {
                            let mut changed = false;
                            let cleaned = |exclude: &str| -> Vec<String> {
                                let mut out = Vec::with_capacity(viewers.len());
                                for id in &viewers {
                                    if id != exclude && !out.iter().any(|existing| existing == id) {
                                        out.push(id.clone());
                                    }
                                }
                                out
                            };
                            if share.as_ref().is_some_and(|share| share.key.as_ref() == Some(&stream_key))
                                && let Some(sharing) = state.sharing.as_mut()
                            {
                                let next_viewers = cleaned(&me);
                                if sharing.viewers != next_viewers {
                                    sharing.viewers = next_viewers;
                                    changed = true;
                                }
                            }
                            for w in &mut watches {
                                if w.key == stream_key {
                                    w.set_paused(paused);
                                    if let Some(shown) = state.watching.iter_mut().find(|s| s.user == w.user) {
                                        let next_viewers = cleaned(&w.user);
                                        if shown.viewers != next_viewers {
                                            shown.viewers = next_viewers;
                                            changed = true;
                                        }
                                    }
                                }
                            }
                            if changed {
                                snapshots.send_replace(state.clone());
                            }
                        }
                        Live::StreamEnded { stream_key, reason } => {
                            // The streamer stopped, or Discord ended watching.
                            if let Some(pos) = watches.iter().position(|w| w.key == stream_key) {
                                let gateway_online = !gateway_grace.is_offline()
                                    && rejoining_voice.is_none()
                                    && discord_states.borrow().status == Status::Online;
                                let still_live = streamer_still_live(
                                    state,
                                    &discord_states.borrow(),
                                    &channel,
                                    &watches[pos].user,
                                );
                                let permanent = is_permanent_watch_end(
                                    reason.as_deref(),
                                    still_live,
                                    watches[pos].opening.is_some(),
                                );
                                let recovery = {
                                    let watch = &mut watches[pos];
                                    decide_watch_recovery(
                                        gateway_online,
                                        permanent,
                                        still_live,
                                        &mut watch.not_live_since,
                                        &mut watch.reconnect,
                                        false,
                                        std::time::Instant::now(),
                                    )
                                };
                                match recovery {
                                    WatchRecovery::ParkForGateway => {
                                        tracing::warn!(
                                            target: "yapfast_stream",
                                            reason = reason.as_deref().unwrap_or("none"),
                                            still_live,
                                            gateway_online,
                                            "parking watched stream on STREAM_DELETE until gateway recovers"
                                        );
                                        watches[pos].park_for_gateway(state);
                                    }
                                    WatchRecovery::Reconnect(delay) => {
                                        tracing::warn!(
                                            target: "yapfast_stream",
                                            reason = reason.as_deref().unwrap_or("none"),
                                            still_live,
                                            gateway_online,
                                            delay_ms = delay.as_millis() as u64,
                                            "reconnecting watched stream after STREAM_DELETE"
                                        );
                                        watches[pos].schedule_reconnect(discord, state, delay);
                                    }
                                    WatchRecovery::Stop => {
                                        tracing::warn!(
                                            target: "yapfast_stream",
                                            reason = reason.as_deref().unwrap_or("none"),
                                            still_live,
                                            gateway_online,
                                            "stopping watched stream on STREAM_DELETE"
                                        );
                                        let stopped = watches.remove(pos);
                                        let user = stopped.user.clone();
                                        stopped.stop(discord, state);
                                        if focused_stream.as_deref() == Some(&user) {
                                            focused_stream = watches.first().map(|w| w.user.clone());
                                        }
                                    }
                                }
                                snapshots.send_replace(state.clone());
                            }
                            let share_reconnecting = starting.is_some()
                                || state
                                    .sharing
                                    .as_ref()
                                    .is_some_and(|s| s.phase == SharePhase::Reconnecting);
                            if share.as_ref().is_some_and(|share| share.key.as_ref() == Some(&stream_key))
                                && (!share_reconnecting || reason.as_deref() == Some("user_requested"))
                                && let Some(mut stopped) = share.take()
                            {
                                starting = None;
                                // Discord already removed this stream. A second delete
                                // could reach a replacement with the same stream key.
                                stopped.key = None;
                                stopped.stop(discord, state);
                                if reason.as_deref() != Some("user_requested") {
                                    state.report_error(Some("Discord ended your stream.".into()));
                                }
                                snapshots.send_replace(state.clone());
                            }
                        }
                        // Someone moved this account to another channel of the
                        // server; Discord names its voice server next.
                        Live::VoiceChannel { guild: moved, channel: to } if moved == guild && to != channel => {
                            channel = to;
                            moved_to(state, &discord_states.borrow(), guild, &channel);
                            snapshots.send_replace(state.clone());
                        }
                        // Discord moved the call to another voice server: the
                        // call carries on there.
                        Live::VoiceMoved { guild: moved, server: next } if moved == guild => {
                            if dropped || moving.is_some() || connected_channel != channel
                                || next.endpoint != server.endpoint || next.token != server.token
                                || next.session_id != server.session_id
                            {
                                if moving.as_ref().is_some_and(|(target, assigned, _)|
                                    target == &channel && assigned.endpoint == next.endpoint
                                    && assigned.token == next.token && assigned.session_id == next.session_id)
                                {
                                    continue;
                                }
                                tracing::info!("Discord moved the call to another voice server");
                                let request = call.move_to(&next, &channel);
                                moving = Some((channel.clone(), next, Box::pin(request)));
                            }
                        }
                        // Or a stream this account shares or watches.
                        Live::StreamMoved(next) => {
                            if starting.is_none()
                                && let Some(going) = share.as_mut().filter(|going| going.key.as_ref() == Some(&next.stream_key))
                                && let Err(error) = going.worker.send(&next)
                                && let Some(stopped) = share.take()
                            {
                                stopped.stop(discord, state);
                                state.report_error(Some(error.to_string()));
                            }
                            for w in &mut watches {
                                if w.key == next.stream_key {
                                    if let Some(shown) = state.watching.iter_mut().find(|s| s.user == w.user) {
                                        shown.opening = true;
                                    }
                                    if !state.reconnecting_watches.iter().any(|u| u == &w.user) {
                                        state.reconnecting_watches.push(w.user.clone());
                                    }
                                    if let Err(error) = w.open(&next, state, last_duck) {
                                        tracing::warn!(error = format!("{error:#}"), "could not reopen moved stream");
                                        w.schedule_reconnect(discord, state, Duration::from_secs(1));
                                    }
                                }
                            }
                            snapshots.send_replace(state.clone());
                        }
                        _ => {}
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "Discord voice event stream lagged; continuing with snapshot reconciliation");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        live_closed = true;
                        tracing::warn!("Discord voice event stream closed");
                    }
                },
                Some(reason) = endings.recv() => {
                    // Discord ends the connection when it moves the call,
                    // perhaps before it says where to.
                    tracing::warn!(%reason, "Discord voice disconnected");
                    dropped = true;
                    lost.as_mut().reset(tokio::time::Instant::now() + MOVE_GRACE);
                }
                result = async {
                    match moving.as_mut() {
                        Some((_, _, request)) => request.await,
                        None => std::future::pending().await,
                    }
                } => {
                    let (target, next, _) = moving.take().expect("move in progress");
                    match result {
                        Ok(()) => {
                            server = next;
                            connected_channel = target;
                            dropped = false;
                            send_self_state(discord, guild, &channel, state);
                            if std::mem::take(&mut reopen_watches_after_move) {
                                reopen_watched_streams(
                                    discord,
                                    &discord_states.borrow(),
                                    &channel,
                                    state,
                                    &mut watches,
                                    &mut focused_stream,
                                );
                                snapshots.send_replace(state.clone());
                            }
                        }
                        Err(error) => {
                            if call.is_ended() && !gateway_grace.is_offline() {
                                tracing::info!(error = format!("{error:#}"), "call thread ended while moving; opening a fresh voice call");
                                reconnecting_call = Some(connect(next, guild, target, hearing.clone()));
                            } else {
                                tracing::warn!(error = format!("{error:#}"), "could not follow the call to its new voice server");
                                dropped = true;
                                lost.as_mut().reset(tokio::time::Instant::now() + MOVE_GRACE);
                            }
                        }
                    }
                }
                rejoined = async {
                    match rejoining_voice.as_mut() {
                        Some(request) => request.await,
                        None => std::future::pending().await,
                    }
                }, if rejoining_voice.is_some() => {
                    rejoining_voice = None;
                    match rejoined {
                        Ok(next) => {
                            if call.is_ended() {
                                tracing::info!("previous call ended during outage; connecting fresh voice call after gateway reconnect");
                                reconnecting_call = Some(connect(next, guild, channel.clone(), hearing.clone()));
                            } else {
                                tracing::info!("rejoined Discord voice after gateway reconnect");
                                let request = call.move_to(&next, &channel);
                                moving = Some((channel.clone(), next, Box::pin(request)));
                            }
                        }
                        Err(error) => {
                            if gateway_grace.is_offline() {
                                tracing::warn!(error = format!("{error:#}"), "voice rejoin interrupted by gateway disconnect");
                            } else {
                                bail!("Lost the connection to Discord: {error}");
                            }
                        }
                    }
                }
                rebuilt = async {
                    match reconnecting_call.as_mut() {
                        Some(request) => request.await,
                        None => std::future::pending().await,
                    }
                }, if reconnecting_call.is_some() => {
                    reconnecting_call = None;
                    match rebuilt {
                        Ok((next, mut next_call)) => {
                            let (next_mic, input) = live_microphone();
                            let next_track = next_call.play(input);
                            // Always start paused so `discord_audio::capture` opens the gate
                            // only on real speech / push-to-talk instead of hot-micing.
                            let _ = next_track.pause();
                            microphone = next_mic;
                            track = next_track;
                            if !state.muted && capture.is_some() {
                                capture = None;
                                match open_discord_microphone(state, &reverse, &microphone, &track, &microphone_thread) {
                                    Ok(opened) => capture = Some(opened),
                                    Err(error) => {
                                        state.muted = true;
                                        state.report_error(Some(error.to_string()));
                                    }
                                }
                            }
                            cameras = Cameras::start(&next_call);
                            link = next_call.stats();
                            *shared_stats
                                .write()
                                .unwrap_or_else(|poisoned| poisoned.into_inner()) = link.clone();
                            call = next_call;
                            if let Some(stopped) = filming.take() {
                                stopped.stop(&mut call);
                                let started = filming.insert(Filming::start(&mut call));
                                opening = Some(Box::pin(started.open(state.camera.as_deref())));
                                state.camera_phase = CameraPhase::Starting;
                            }
                            server = next;
                            connected_channel = channel.clone();
                            dropped = false;
                            send_self_state(discord, guild, &channel, state);
                            if std::mem::take(&mut reopen_watches_after_move) {
                                reopen_watched_streams(
                                    discord,
                                    &discord_states.borrow(),
                                    &channel,
                                    state,
                                    &mut watches,
                                    &mut focused_stream,
                                );
                            }
                            snapshots.send_replace(state.clone());
                        }
                        Err((_, error)) => {
                            if gateway_grace.is_offline() {
                                tracing::warn!(error = format!("{error:#}"), "fresh voice reconnect interrupted by gateway disconnect");
                            } else {
                                bail!("Lost the connection to Discord: {error}");
                            }
                        }
                    }
                }
                () = &mut lost, if dropped && moving.is_none() && rejoining_voice.is_none() && reconnecting_call.is_none() && !gateway_grace.is_offline() => {
                    bail!("Discord voice disconnected. Join again to reconnect.");
                }
                () = &mut gateway_deadline, if gateway_grace.is_offline() => {
                    bail!("Lost the connection to Discord. Join again when it's back.");
                }
                changed = discord_states.changed() => {
                    if changed.is_err() {
                        bail!("Lost the connection to Discord. Join again when it's back.");
                    }
                    let snapshot = discord_states.borrow().clone();
                    let now = tokio::time::Instant::now();
                    match gateway_grace.on_snapshot(
                        &snapshot.status,
                        snapshot.offline_fatal,
                        snapshot.gateway_session.as_deref(),
                        now,
                    ) {
                        GatewayTransition::FatalOffline => {
                            bail!("Lost the connection to Discord. Join again when it's back.");
                        }
                        GatewayTransition::EnterGrace => {
                            rejoining_voice = None;
                            reconnecting_call = None;
                            gateway_deadline.as_mut().reset(now + GATEWAY_OFFLINE_GRACE);
                            tracing::warn!(
                                status = ?snapshot.status,
                                grace_secs = GATEWAY_OFFLINE_GRACE.as_secs(),
                                watches = watches.len(),
                                "Discord gateway disconnected during call; waiting for reconnect"
                            );
                        }
                        GatewayTransition::RecoveredSameSession => {
                            tracing::info!(
                                watches = watches.len(),
                                "Discord gateway recovered on the same session; keeping active call and streams"
                            );
                            let mut resumed_any = false;
                            for w in &mut watches {
                                if w.waiting_for_gateway {
                                    w.schedule_reconnect(discord, state, Duration::ZERO);
                                    resumed_any = true;
                                }
                            }
                            if (dropped || call.is_ended())
                                && moving.is_none()
                                && rejoining_voice.is_none()
                                && reconnecting_call.is_none()
                            {
                                let (discord, guild, channel) = (discord.clone(), guild.to_owned(), channel.clone());
                                rejoining_voice = Some(Box::pin(async move {
                                    discord.join(&guild, &channel).await
                                }));
                            }
                            if resumed_any {
                                snapshots.send_replace(state.clone());
                            }
                        }
                        GatewayTransition::RecoveredNewSession => {
                            tracing::info!(
                                watches = watches.len(),
                                "Discord gateway opened a new session; rejoining voice and reopening watched streams"
                            );
                            reopen_watches_after_move = !watches.is_empty();
                            reconnecting_call = None;
                            let (discord, guild, channel) = (discord.clone(), guild.to_owned(), channel.clone());
                            rejoining_voice = Some(Box::pin(async move {
                                discord.join(&guild, &channel).await
                            }));
                        }
                        GatewayTransition::NoChange => {}
                    }
                    // A channel made for the call may be named only now.
                    if snapshot.status == Status::Online
                        && let Some(name) = call_name(&snapshot, guild, &channel)
                        && name != state.name
                    {
                        state.name = name.to_owned();
                        snapshots.send_replace(state.clone());
                    }
                }
                () = cameras.shown.notified() => {}
                _ = ticks.tick() => {}
            }
        }
        if let Some(old) = speakers.as_ref() {
            old.stop();
        }
        hearing.set_output(None);
        drop(speakers);
        Ok(())
    }
    .await;
    hearing.bus.lock().unwrap().reset();
    state.media = Default::default();
    if let Some(stopped) = share.take() {
        stopped.stop(discord, state);
    }
    for stopped in watches.drain(..) {
        stopped.stop(discord, state);
    }
    state.leaving();
    snapshots.send_replace(state.clone());
    drop(ringback);
    drop(capture);
    drop(opening);
    if let Some(stopped) = filming.take() {
        stopped.stop(&mut call);
    }
    drop(cameras);
    hearing.set_output(None);
    call.leave();
    discord.leave(guild);
    result
}

/// Opens the chosen speakers, or the system default if they're gone.
fn open_discord_speakers(
    state: &State,
    played: &std::sync::mpsc::SyncSender<Vec<i16>>,
    hearing: &Hearing,
) -> Result<Speakers> {
    let (speakers, output) = match discord_audio::speakers(state.speaker.as_deref(), played.clone())
    {
        Ok(opened) => opened,
        Err(error) if state.speaker.is_some() => {
            tracing::warn!(%error, "using the default speakers");
            discord_audio::speakers(None, played.clone())?
        }
        Err(error) => return Err(error),
    };
    hearing.set_output(Some(output));
    Ok(speakers)
}

/// Opens the chosen microphone, or the system default if it's gone.
fn open_discord_microphone(
    state: &State,
    reverse: &discord_audio::Reverse,
    microphone: &yapfast_discord::voice::Microphone,
    track: &yapfast_discord::voice::Track,
    thread: &discord_audio::MicrophoneThread,
) -> Result<Capture> {
    let open = |id: Option<&str>| {
        discord_audio::capture(
            thread,
            id,
            reverse.clone(),
            microphone.clone(),
            track.clone(),
        )
    };
    match open(state.microphone.as_deref()) {
        Ok(capture) => Ok(capture),
        Err(error) if state.microphone.is_some() => {
            tracing::warn!(%error, "using the default microphone");
            open(None)
        }
        Err(error) => Err(error),
    }
}

/// Everyone in the Discord voice channel, this account first, with a feed
/// for each camera on: this account's `own`, and the others' from
/// `cameras`, which keeps one for each who films.
#[allow(clippy::too_many_arguments)]
fn discord_participants(
    snapshot: &yapfast_discord::service::Snapshot,
    channel: &str,
    me: &str,
    state: &State,
    speaking: &[u64],
    talking: bool,
    own: Option<&crate::picture::Feed>,
    cameras: &mut Cameras,
) -> Vec<Participant> {
    let members = snapshot.voice.get(channel).into_iter().flatten();
    let filming: Vec<u64> = members
        .clone()
        .filter(|member| member.video && member.user_id != me)
        .filter_map(|member| member.user_id.parse().ok())
        .collect();
    cameras.film(&filming);
    let mut participants: Vec<Participant> = members
        .map(|member| {
            let local = member.user_id == me;
            let video = if local {
                own.cloned()
            } else {
                member
                    .user_id
                    .parse()
                    .ok()
                    .and_then(|user| cameras.feed(user))
            };
            Participant {
                id: member.user_id.clone(),
                user: member.name.clone(),
                person: member.user_id.clone(),
                local,
                muted: if local {
                    state.muted || member.server_muted
                } else {
                    member.muted
                },
                deafened: if local {
                    state.deafened || member.server_deafened
                } else {
                    member.deafened
                },
                server_muted: member.server_muted,
                server_deafened: member.server_deafened,
                speaking: if local {
                    talking && !state.muted
                } else {
                    member
                        .user_id
                        .parse()
                        .is_ok_and(|user: u64| speaking.contains(&user))
                },
                connected: true,
                problem: None,
                avatar: Some(member.avatar.clone()),
                color: member.color,
                streaming: member.streaming,
                video,
            }
        })
        .collect();
    // Those a DM call rings, until they answer or it stops ringing them.
    let ringing = snapshot
        .conversations
        .iter()
        .find(|conversation| conversation.id == channel)
        .map_or(&[][..], |conversation| conversation.ringing.as_slice());
    for member in ringing {
        if member.user_id != me
            && !participants
                .iter()
                .any(|person| person.id == member.user_id)
        {
            participants.push(Participant {
                id: member.user_id.clone(),
                user: member.name.clone(),
                person: member.user_id.clone(),
                local: false,
                muted: false,
                deafened: false,
                server_muted: false,
                server_deafened: false,
                speaking: false,
                connected: false,
                problem: Some("Calling...".into()),
                avatar: Some(member.avatar.clone()),
                color: None,
                streaming: false,
                video: None,
            });
        }
    }
    participants.sort_by_key(|person| std::cmp::Reverse(person.local));
    participants
}

/// Shows the call in `channel`, where someone moved this account.
fn moved_to(state: &mut State, snapshot: &Snapshot, guild: &str, channel: &str) {
    tracing::info!("moved to another voice channel");
    state.room = Some(crate::discord::room_id(guild, channel));
    if let Some(name) = call_name(snapshot, guild, channel) {
        state.name = name.to_owned();
    }
}

/// The name of the voice channel or DM call, once Discord said it.
fn call_name<'a>(snapshot: &'a Snapshot, guild: &str, channel: &str) -> Option<&'a str> {
    if guild == PRIVATE {
        snapshot
            .conversations
            .iter()
            .find(|found| found.id == channel)
            .map(|found| found.name.as_str())
    } else {
        snapshot
            .servers
            .iter()
            .flat_map(|server| &server.voice_channels)
            .find(|found| found.id == channel)
            .map(|found| found.name.as_str())
    }
}

/// Whether nobody but this account is in a call.
fn alone(snapshot: &yapfast_discord::service::Snapshot, channel: &str, me: &str) -> bool {
    snapshot
        .voice
        .get(channel)
        .into_iter()
        .flatten()
        .all(|member| member.user_id == me)
}

fn streamer_still_live(state: &State, snapshot: &Snapshot, channel: &str, user: &str) -> bool {
    state
        .participants
        .iter()
        .any(|person| person.id == user && person.streaming)
        || snapshot
            .voice
            .get(channel)
            .into_iter()
            .flatten()
            .any(|member| member.user_id == user && member.streaming)
}

fn reopen_watched_streams(
    discord: &Discord,
    snapshot: &Snapshot,
    channel: &str,
    state: &mut State,
    watches: &mut Vec<Watch>,
    focused_stream: &mut Option<String>,
) {
    let mut keep = Vec::with_capacity(watches.len());
    for mut w in watches.drain(..) {
        let still_live = streamer_still_live(state, snapshot, channel, &w.user);
        if still_live
            || w.not_live_since
                .is_none_or(|since| since.elapsed() < STREAMER_ABSENT_GRACE)
        {
            if still_live {
                w.not_live_since = None;
            }
            w.schedule_reconnect(discord, state, Duration::ZERO);
            keep.push(w);
        } else {
            tracing::warn!(
                target: "yapfast_stream",
                reason = "streamer_absent_on_reopen",
                still_live,
                gateway_online = true,
                "stopping watched stream"
            );
            let user = w.user.clone();
            w.stop(discord, state);
            if focused_stream.as_deref() == Some(&user) {
                *focused_stream = None;
            }
        }
    }
    *watches = keep;
    if focused_stream.is_none() {
        *focused_stream = watches.first().map(|w| w.user.clone());
    }
}

fn is_permanent_watch_end(reason: Option<&str>, still_live: bool, opening: bool) -> bool {
    match reason {
        Some("call_ended" | "unauthorized") => true,
        Some("user_requested") => !still_live && !opening,
        Some("stream_ended") => !still_live,
        _ => false,
    }
}

fn is_permanent_watch_open_error(message: &str) -> bool {
    matches!(
        message,
        "You aren't allowed to stream or watch here."
            | "The stream is full."
            | "That isn't a stream Yapfast knows how to watch."
    )
}

/// Filters out normal stream-end / broadcaster-left disconnect messages so
/// watching a stream that stops or whose host leaves never pops an error banner.
fn watch_stop_error(error: Option<String>, still_live: bool) -> Option<String> {
    if !still_live {
        return None;
    }
    error.filter(|message| {
        !matches!(
            message.as_str(),
            "The stream ended before it started." | "The stream was stopped before it started."
        ) && !message.starts_with("Lost the stream:")
    })
}

/// Computes `(self_mute, self_deaf, self_video)` sent to Discord Gateway.
/// Under Fake Deafen, Discord receives `(true, true)` while local audio stays real.
pub(crate) fn wire_self_state(state: &State) -> (bool, bool, bool) {
    let wire_deaf = state.deafened || state.fake_deafen;
    let wire_mute = state.muted || state.fake_deafen;
    (wire_mute, wire_deaf, state.camera_phase == CameraPhase::On)
}

fn send_self_state(discord: &Discord, guild: &str, channel: &str, state: &State) {
    let (mute, deaf, video) = wire_self_state(state);
    discord.set_self(guild, channel, mute, deaf, video);
}

pub(crate) fn apply_deafen_command(state: &mut State, hearing: &Hearing, deafened: bool) -> bool {
    if deafened {
        if !state.deafened {
            state.muted_before_deafen = state.muted;
        }
        state.fake_deafen = false;
        state.muted = true;
        state.deafened = true;
        hearing.set_deafened(true);
        false
    } else {
        let should_unmute = state.deafened && !state.muted_before_deafen;
        state.deafened = false;
        state.muted_before_deafen = false;
        hearing.set_deafened(false);
        should_unmute
    }
}

pub(crate) fn apply_joining_command(
    state: &mut State,
    hearing: &Hearing,
    command: Command,
) -> bool {
    match command {
        Command::Mute(true) => {
            state.muted = true;
            if state.deafened {
                state.muted_before_deafen = true;
            }
            true
        }
        Command::Mute(false) => {
            if state.deafened {
                state.deafened = false;
                hearing.set_deafened(false);
            }
            state.muted_before_deafen = false;
            state.muted = false;
            true
        }
        Command::Deafen(deafened) => {
            if apply_deafen_command(state, hearing, deafened) {
                state.muted = false;
            }
            true
        }
        Command::DeafenOnJoin { muted_before } => {
            state.muted_before_deafen = muted_before;
            state.fake_deafen = false;
            state.muted = true;
            state.deafened = true;
            hearing.set_deafened(true);
            true
        }
        Command::FakeDeafen(enabled) => {
            apply_fake_deafen_command(state, hearing, enabled);
            true
        }
        _ => false,
    }
}

pub(crate) fn apply_fake_deafen_command(state: &mut State, hearing: &Hearing, enabled: bool) {
    state.fake_deafen = enabled;
    if enabled && state.deafened {
        state.deafened = false;
        hearing.set_deafened(false);
    }
}

#[cfg(test)]
mod tests;
