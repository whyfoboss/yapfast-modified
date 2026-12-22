//! The gateway session: connecting, then answering Yapfast's requests and
//! taking in Discord's events until the connection ends, and reconnecting.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, RwLock},
};

use anyhow::{Result, anyhow};
use serde_json::Value;
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::{Duration, Instant, Sleep},
};

use super::{
    Live, Request, SAFETY_HUB_COOLDOWN, SafetyState, Snapshot, Status, apply_safety_state,
    live::live_events, member_lists::MemberLists, member_search::MemberSearches, now_ms,
    publisher::Publisher, read_acks::ReadAcks, server, stream_openings::StreamOpenings,
    tracker::Tracker, voice_join::VoiceJoin,
};
use crate::{
    api::Api,
    cache,
    event::Event,
    gateway::{Closed, Dispatch, Gateway, Reconnects, TooManyIdentifies},
    message::{self, Names},
    ready,
    settings::Away,
    token,
};

/// What outlasts a session: the handle's channels and what Yapfast has on screen.
pub(super) struct Shared {
    pub(super) snapshots: watch::Sender<Arc<Snapshot>>,
    pub(super) live: broadcast::Sender<Live>,
    pub(super) voice_live: broadcast::Sender<Live>,
    pub(super) names: Arc<RwLock<Names>>,
    pub(super) presences: Arc<RwLock<super::PresenceCache>>,
    /// The notes this account has read: USER_NOTE_UPDATE changes them, and a
    /// new session, which may have missed some, forgets them.
    pub(super) notes: super::Notes,
    pub(super) api: Arc<Api>,
    pub(super) credentials: Arc<tokio::sync::Mutex<()>>,
    pub(super) lists: MemberLists,
    /// The presence this session last sent, which it identifies with again.
    pub(super) presence: Value,
    /// The game this account plays, as Rich Presence or detection says.
    pub(super) activity: watch::Receiver<Option<Arc<Value>>>,
    pub(super) music_playback: Option<crate::own_activity::MusicPlayback>,
    pub(super) custom_activity: Option<crate::own_activity::CustomPresence>,
    /// Whether the account shares it, which runs or stops what finds it.
    pub(super) show_game: watch::Sender<bool>,
    /// Nobody has used Yapfast since then, in Unix milliseconds, and whether
    /// it may show idle; see [`settings::Away`].
    pub(super) inactive: Option<(u64, bool)>,
    /// The server and channel or thread on screen, and a thread beside it,
    /// kept through reconnecting.
    pub(super) viewing: Option<(String, String)>,
    pub(super) beside: Option<(String, String)>,
    pub(super) safety: Arc<Mutex<SafetyState>>,
}

impl Shared {
    fn send_live(&self, event: Live) {
        if event.is_voice_control() && self.voice_live.receiver_count() > 0 {
            let _ = self.voice_live.send(event.clone());
        }
        let _ = self.live.send(event);
    }
}

pub(super) async fn run(mut requests: mpsc::UnboundedReceiver<Request>, mut shared: Shared) {
    let snapshots = shared.snapshots.clone();
    let mut reconnects = Reconnects::default();
    let started = tokio::time::Instant::now();
    // With the build number kept from the last start, the web client's page
    // loads beside connecting, rather than before it.
    if let Ok(Some(kept)) = tokio::task::spawn_blocking(crate::cache::build_number).await {
        crate::client::recall_build_number(kept);
    }
    tracing::debug!(target: "yapfast_startup", ms = started.elapsed().as_millis() as u64,
        cached = crate::client::has_build_number(), "Discord build cache read");
    // The built-in number already covers a missing or unavailable page. Let
    // the lookup run during the gateway handshake on a cold start too.
    let api = shared.api.clone();
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        api.learn_build_number().await;
        tracing::debug!(target: "yapfast_startup", ms = started.elapsed().as_millis() as u64, "Discord build page checked");
    });
    'connect: loop {
        let mut token = shared.api.token().clone();
        snapshots.send_modify(|snapshot| {
            let snapshot = Arc::make_mut(snapshot);
            snapshot.status = Status::Connecting;
            snapshot.offline_fatal = false;
            snapshot.presence_preview = Default::default();
        });
        let connect = async {
            let playing = *shared.show_game.borrow();
            let _ = crate::own_activity::merge_with_custom(
                &mut shared.presence,
                shared.activity.borrow().as_deref().filter(|_| playing),
                shared.music_playback.as_ref(),
                shared.custom_activity.as_ref().filter(|_| playing),
                true,
            );
            let guild_versions: std::collections::HashMap<String, String> = shared
                .snapshots
                .borrow()
                .servers
                .iter()
                .filter_map(|server| {
                    if server.unavailable
                        || (server.text_channels.is_empty()
                            && server.voice_channels.is_empty()
                            && server.roles.is_empty())
                    {
                        return None;
                    }
                    let version = server.version.as_ref()?;
                    Some((server.id.clone(), version.clone()))
                })
                .collect();
            Gateway::connect_with_versions(
                &token,
                shared.presence.clone(),
                guild_versions,
                &mut reconnects,
            )
            .await
        };
        let connected = tokio::select! {
            connected = connect => connected,
            () = snapshots.closed() => return,
        };
        let (error, up) = match connected {
            Ok((gateway, ready)) => {
                if let Some(refreshed) = ready::auth_token(&ready) {
                    relogin(
                        &shared.api,
                        &shared.credentials,
                        refreshed,
                        Some(&token),
                        ready["user"]["id"].as_str(),
                        || (),
                    )
                    .await;
                    token = refreshed.to_owned();
                }
                gateway.relogin(shared.api.token().as_str());
                let started = tokio::time::Instant::now();
                let ended = connected_session(gateway, ready, &mut requests, &mut shared).await;
                shared.lists.disconnected();
                match ended {
                    Ended::Dropped => return,
                    Ended::Failed(error) => (error, Some(started.elapsed())),
                }
            }
            Err(error) => (error, None),
        };
        if shared.api.token().as_str() != token {
            continue;
        }
        tracing::warn!(%error, "Discord connection ended");
        let stopped = if error.downcast_ref::<Closed>().is_some_and(Closed::is_final) {
            Some("Discord refused the saved login. Link your Discord account again.")
        } else if error.downcast_ref::<TooManyIdentifies>().is_some() {
            Some(
                "Discord keeps ending the connection, so Yapfast stopped reconnecting. Restart Yapfast to try again.",
            )
        } else {
            None
        };
        if let Some(reason) = stopped {
            snapshots.send_modify(|snapshot| {
                let snapshot = Arc::make_mut(snapshot);
                snapshot.status = Status::Offline(reason.into());
                snapshot.offline_fatal = true;
                snapshot.gateway_session = None;
                snapshot.voice.clear();
                snapshot.presence_preview = Default::default();
            });
            // Keep answering until Yapfast drops the handles.
            while let Some(request) = requests.recv().await {
                if (matches!(request, Request::Relogin(_)) && shared.api.token().as_str() != token)
                    || matches!(request, Request::Reconnect)
                {
                    reconnects = Reconnects::default();
                    continue 'connect;
                }
                refuse(request, &mut shared);
            }
            return;
        }
        snapshots.send_modify(|snapshot| {
            let snapshot = Arc::make_mut(snapshot);
            snapshot.status = Status::Offline("Can't reach Discord. Reconnecting...".into());
            snapshot.offline_fatal = false;
            snapshot.voice.clear();
            snapshot.presence_preview = Default::default();
        });
        let wait = tokio::time::sleep(reconnects.wait(&error, up));
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => break,
                request = requests.recv() => match request {
                    Some(Request::Relogin(_)) if shared.api.token().as_str() != token => break,
                    Some(Request::Reconnect) => {
                        reconnects = Reconnects::default();
                        break;
                    }
                    Some(request) => refuse(request, &mut shared),
                    None => return,
                },
            }
        }
    }
}

/// Update both live clients and the persisted credential in rotation order.
pub(super) async fn relogin(
    api: &Api,
    credentials: &tokio::sync::Mutex<()>,
    token: &str,
    identified_with: Option<&str>,
    id: Option<&str>,
    notify: impl FnOnce(),
) {
    let _serial = credentials.lock().await;
    let previous = api.token().clone();
    if previous == token || identified_with.is_some_and(|used| previous != used) {
        return;
    }
    tracing::info!("Discord refreshed the login");
    api.relogin(token);
    notify();
    let token = token.to_owned();
    let id = id.map(str::to_owned);
    let stored = tokio::task::spawn_blocking(move || {
        cache::relogin(&previous, &token);
        token::store_refreshed(id.as_deref(), &previous, &token)
    })
    .await;
    if let Ok(Err(error)) = stored {
        tracing::warn!(%error, "could not save Discord's refreshed login");
    }
}

/// Answers a request while disconnected. Viewing a channel, being idle,
/// and sharing the game played are remembered.
fn refuse(request: Request, shared: &mut Shared) {
    match request {
        Request::Join { reply, .. } => {
            let _ = reply.send(Err(anyhow!(
                "Discord isn't connected right now. Try again in a moment."
            )));
        }
        Request::View { guild, channel } => {
            shared.viewing = channel.clone().map(|channel| (guild.clone(), channel));
            shared.lists.view_offline(&shared.snapshots, guild, channel);
        }
        Request::Beside { guild, thread } => {
            shared.beside = thread.map(|thread| (guild, thread));
        }
        // The next session shows it once it connects.
        Request::Inactive(since, show_idle) => {
            shared.inactive = since.map(|since| (since, show_idle));
        }
        Request::MusicPlayback(playback) => shared.music_playback = playback,
        Request::CustomActivity(custom) => shared.custom_activity = custom,
        // The settings changed already; what finds the game stops or
        // runs now, and the next READY says the same.
        Request::ShowGame(shown) => {
            shared.show_game.send_replace(shown);
            shared.snapshots.send_modify(|snapshot| {
                let snapshot = Arc::make_mut(snapshot);
                if snapshot.show_game != shown {
                    snapshot.persistent_version = snapshot.persistent_version.wrapping_add(1);
                }
                snapshot.show_game = shown;
                snapshot.playing = None;
                if !shown {
                    snapshot.presence_preview = Default::default();
                }
            });
        }
        _ => {}
    }
}

enum Ended {
    /// Every handle was dropped.
    Dropped,
    Failed(anyhow::Error),
}

async fn connected_session(
    gateway: Gateway,
    ready: Value,
    requests: &mut mpsc::UnboundedReceiver<Request>,
    shared: &mut Shared,
) -> Ended {
    let Some(me) = ready::user_id(&ready).map(str::to_owned) else {
        return Ended::Failed(anyhow!("Discord's READY had no user"));
    };
    let started = tokio::time::Instant::now();
    let earlier = shared.snapshots.borrow().servers.clone();
    let mut tracker = Tracker::from_ready_with_earlier(me, &ready, shared.names.clone(), &earlier);
    tracker.share_presences(shared.presences.clone());
    shared
        .notes
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
    // READY can contain tens of megabytes of JSON. Only the parsed account
    // state is needed while connected; release the payload before waiting.
    drop(ready);
    trim_startup_heap();
    tracker.keep_unavailable(&earlier);
    for (guild, channel) in shared.viewing.iter().chain(&shared.beside) {
        tracker.keep_thread(&earlier, guild, channel);
    }
    drop(earlier);
    if let Some((guild, channel)) = &shared.viewing {
        tracker.view(guild, Some(channel));
    }
    tracker.beside(shared.beside.as_ref().map(|(_, thread)| thread.as_str()));
    let mut presence_preview = gateway.presence_preview();
    let initial_preview = presence_preview.borrow_and_update().clone();
    if let Some(sent) = initial_preview.sent_presence.as_deref() {
        shared.presence = sent.clone();
        shared.lists.own_presence(&tracker, sent);
    }
    let mut snapshot = tracker.snapshot();
    snapshot.presence_preview = initial_preview;
    apply_safety_state(&mut snapshot, &shared.safety);
    shared.snapshots.send_replace(Arc::new(snapshot));
    if needs_safety_hub(tracker.user_flags) {
        spawn_safety_hub(
            shared.api.clone(),
            shared.safety.clone(),
            shared.snapshots.clone(),
            tracker.user_flags,
        );
    }
    tracing::debug!(target: "yapfast_startup", ms = started.elapsed().as_millis() as u64, "Discord online snapshot published");
    // Discord's client counts every command index out of date in a new
    // session.
    let _ = shared
        .live
        .send(Live::CommandIndexStale(crate::commands::Stale::All));
    let quiet = tracker.next_quiet(now_ms());
    let queued_presence = shared.presence.clone();
    let soundcloud_rpc_clients = crate::own_activity::subscribe_soundcloud_rpc_clients();
    let had_soundcloud_rpc_client = *soundcloud_rpc_clients.borrow() > 0;
    let mut session = Session {
        last_soundcloud: None,
        last_rpc_identity: None,
        late_soundcloud_artwork: crate::own_activity::subscribe_late_soundcloud_artwork(),
        soundcloud_rpc_clients,
        had_soundcloud_rpc_client,
        disabled_games: crate::game_detection::custom_games::subscribe_disabled(),
        queued_presence,
        queued_artwork_pending: false,
        smtc_supersedes_rpc: false,
        waiting_for_rpc: false,
        rpc_catchup: Box::pin(tokio::time::sleep(until(None))),
        waiting_for_smtc_timeline: false,
        smtc_timeline_catchup: Box::pin(tokio::time::sleep(until(None))),
        waiting_for_smtc_pause: false,
        smtc_pause_catchup: Box::pin(tokio::time::sleep(until(None))),
        gateway,
        publisher: Publisher::new(shared.snapshots.clone()),
        acks: ReadAcks::new(shared.api.clone()),
        status_ends: Box::pin(tokio::time::sleep(status_left(&tracker))),
        mute_end: tracker.unreads.next_mute_end(),
        mutes_end: Box::pin(tokio::time::sleep(until(tracker.unreads.next_mute_end()))),
        quiet,
        quiets: Box::pin(tokio::time::sleep(until(quiet))),
        away_change: None,
        away_changes: Box::pin(tokio::time::sleep(until(None))),
        tracker,
        shared,
        join: VoiceJoin::new(),
        streams: StreamOpenings::new(),
        searches: MemberSearches::default(),
        previews: mpsc::unbounded_channel(),
    };
    if let Err(error) = session.connect().await {
        return Ended::Failed(error);
    }
    session.run(requests, &mut presence_preview).await
}

/// glibc and Windows heaps otherwise hold freed READY allocations for the
/// session. Trim once after parsing, before the session starts handling
/// requests.
fn trim_startup_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim only returns unused allocator pages to the OS.
        unsafe { malloc_trim(0) };
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct OptimizeResources {
            version: u32,
            flags: u32,
        }
        const HEAP_OPTIMIZE_RESOURCES: i32 = 3;
        const CURRENT_VERSION: u32 = 1;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn HeapSetInformation(
                heap_handle: *mut std::ffi::c_void,
                heap_information_class: i32,
                heap_information: *const std::ffi::c_void,
                heap_information_length: usize,
            ) -> i32;
        }
        let info = OptimizeResources {
            version: CURRENT_VERSION,
            flags: 0,
        };
        // SAFETY: `HeapOptimizeResources` (3) with a null handle asks Windows to
        // decommit freed pages across all process heaps without touching cold blocks.
        unsafe {
            HeapSetInformation(
                std::ptr::null_mut(),
                HEAP_OPTIMIZE_RESOURCES,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<OptimizeResources>(),
            );
        }
    }
}

/// Wait for a connected SoundCloud RPC client to deliver track metadata and cover
/// after SMTC reports a track switch; ends immediately when matching RPC arrives.
const RPC_CATCHUP: Duration = Duration::from_millis(500);
/// Wait for Windows SMTC `Paused` after `soundcloud-rs` clears RPC on pause.
const SMTC_PAUSE_CATCHUP: Duration = Duration::from_millis(220);
/// Brief coalesce when SMTC reports a new playing track before its timeline (`duration_ms == 0`).
const SMTC_TIMELINE_CATCHUP: Duration = Duration::from_millis(150);

/// A connected session, and what it waits on.
struct Session<'a> {
    gateway: Gateway,
    tracker: Tracker,
    last_soundcloud: Option<Arc<Value>>,
    last_rpc_identity: Option<(String, String)>,
    late_soundcloud_artwork: watch::Receiver<Option<Arc<Value>>>,
    soundcloud_rpc_clients: watch::Receiver<usize>,
    had_soundcloud_rpc_client: bool,
    disabled_games: watch::Receiver<Vec<String>>,
    queued_presence: Value,
    queued_artwork_pending: bool,
    smtc_supersedes_rpc: bool,
    waiting_for_rpc: bool,
    rpc_catchup: Pin<Box<Sleep>>,
    waiting_for_smtc_timeline: bool,
    smtc_timeline_catchup: Pin<Box<Sleep>>,
    waiting_for_smtc_pause: bool,
    smtc_pause_catchup: Pin<Box<Sleep>>,
    shared: &'a mut Shared,
    publisher: Publisher,
    join: VoiceJoin,
    streams: StreamOpenings,
    searches: MemberSearches,
    acks: ReadAcks,
    /// When the custom status ends by itself.
    status_ends: Pin<Box<Sleep>>,
    /// When the soonest mute in force ends, in Unix milliseconds, and the
    /// wait for it, after which what shows muted changes by itself.
    mute_end: Option<u64>,
    mutes_end: Pin<Box<Sleep>>,
    /// When the next thread this account is in goes quiet, or its next
    /// timeout ends, in Unix milliseconds, and the wait for it, after which
    /// the thread stops listing or the timeout's limits lift.
    quiet: Option<u64>,
    quiets: Pin<Box<Sleep>>,
    /// When being away next changes the presence, in Unix milliseconds,
    /// and the wait for it.
    away_change: Option<u64>,
    away_changes: Pin<Box<Sleep>>,
    /// Discord's answers when asked for message requests' latest messages.
    previews: (mpsc::UnboundedSender<Value>, mpsc::UnboundedReceiver<Value>),
}

impl Session<'_> {
    async fn connect(&mut self) -> Result<()> {
        // This session shows the status the settings hold, as Discord's own apps do.
        self.show_presence().await?;
        self.shared.lists.publish_group(&self.tracker);
        self.ask_previews();
        self.shared
            .lists
            .connect(&self.tracker, &mut self.gateway)
            .await
    }

    async fn run(
        mut self,
        requests: &mut mpsc::UnboundedReceiver<Request>,
        presence_preview: &mut watch::Receiver<crate::gateway::PresencePreview>,
    ) -> Ended {
        loop {
            let done = tokio::select! {
                () = self.publisher.due(), if self.publisher.stale() => {
                    self.publisher.publish(&mut self.tracker, &self.shared.lists, &self.shared.safety);
                    self.quiets_changed();
                    Ok(())
                }
                request = requests.recv() => match request {
                    Some(request) => self.request(request).await,
                    None => {
                        self.gateway.close().await;
                        return Ended::Dropped;
                    }
                },
                () = self.status_ends.as_mut(), if self.tracker.custom_status.as_ref().is_some_and(|custom| custom.expires_at_ms.is_some()) => {
                    self.tracker.custom_status = None;
                    self.tracker.mark_persistent();
                    self.publisher.changed();
                    self.show_presence().await
                }
                () = activity_changed(&mut self.shared.activity) => {
                    let (next_identity, rpc_has_end, rpc_artwork_pending) = {
                        let act_ref = self.shared.activity.borrow();
                        let act = act_ref.as_deref();
                        let identity = act.and_then(|act| {
                            (act["type"] == 2
                                && act["name"]
                                    .as_str()
                                    .is_some_and(|n| n.eq_ignore_ascii_case("SoundCloud")))
                            .then(|| {
                                (
                                    act["details"].as_str().unwrap_or_default().to_owned(),
                                    act["state"].as_str().unwrap_or_default().to_owned(),
                                )
                            })
                        });
                        let has_end = act.is_some_and(|act| act["timestamps"]["end"].is_u64());
                        let art_pending = act.is_some_and(|act| act["_artwork_pending"] == true);
                        (identity, has_end, art_pending)
                    };
                    match next_identity {
                        Some(identity) if self.last_rpc_identity.as_ref() != Some(&identity) => {
                            self.last_rpc_identity = Some(identity);
                            self.smtc_supersedes_rpc = false;
                            self.waiting_for_rpc = false;
                            self.waiting_for_smtc_pause = false;
                            if rpc_has_end || rpc_artwork_pending {
                                self.waiting_for_smtc_timeline = false;
                            }
                            if self.waiting_for_smtc_timeline {
                                self.gateway.set_presence_pending(true);
                                Ok(())
                            } else {
                                self.gateway.set_presence_pending(false);
                                self.show_presence().await
                            }
                        }
                        Some(_) if self.waiting_for_rpc => {
                            let matches_music = {
                                let act_ref = self.shared.activity.borrow();
                                act_ref
                                    .as_deref()
                                    .zip(self.shared.music_playback.as_ref())
                                    .and_then(|(act, music)| {
                                        crate::activity::activity(act).map(|rpc| music.matches(&rpc))
                                    })
                                    .unwrap_or(false)
                            };
                            if matches_music {
                                self.smtc_supersedes_rpc = false;
                                self.waiting_for_rpc = false;
                                self.waiting_for_smtc_pause = false;
                                if rpc_has_end || rpc_artwork_pending {
                                    self.waiting_for_smtc_timeline = false;
                                }
                                if self.waiting_for_smtc_timeline {
                                    self.gateway.set_presence_pending(true);
                                    Ok(())
                                } else {
                                    self.gateway.set_presence_pending(false);
                                    self.show_presence().await
                                }
                            } else {
                                Ok(())
                            }
                        }
                        Some(_) => {
                            self.waiting_for_smtc_pause = false;
                            if rpc_has_end || rpc_artwork_pending {
                                self.waiting_for_smtc_timeline = false;
                            }
                            if self.waiting_for_smtc_timeline {
                                self.gateway.set_presence_pending(true);
                                Ok(())
                            } else {
                                self.show_presence().await
                            }
                        }
                        None => {
                            self.last_rpc_identity = None;
                            self.waiting_for_rpc = false;
                            // `soundcloud-rs` clears RPC on pause, which can arrive tens to hundreds of
                            // milliseconds ahead of Windows SMTC's `Paused` event. Hold off briefly
                            // so we publish `Paused on m:ss` directly instead of flashing a false clear.
                            let rpc_client_alive = !self.had_soundcloud_rpc_client
                                || *self.soundcloud_rpc_clients.borrow() > 0;
                            let await_smtc_pause = self.tracker.show_game
                                && rpc_client_alive
                                && self.shared.activity.borrow().as_deref().is_none_or(|act| {
                                    act["name"]
                                        .as_str()
                                        .is_some_and(|n| n.eq_ignore_ascii_case("SoundCloud"))
                                })
                                && self.last_soundcloud.as_ref().is_some_and(|prev| {
                                    self.shared.music_playback.as_ref().is_some_and(|music| {
                                        music.start_ms.is_some()
                                            && crate::activity::activity(prev)
                                                .is_some_and(|rpc| music.matches(&rpc))
                                    })
                                });
                            if await_smtc_pause {
                                self.waiting_for_smtc_pause = true;
                                self.smtc_pause_catchup
                                    .as_mut()
                                    .reset(Instant::now() + SMTC_PAUSE_CATCHUP);
                                self.gateway.set_presence_pending(true);
                                Ok(())
                            } else {
                                self.waiting_for_smtc_pause = false;
                                self.waiting_for_smtc_timeline = false;
                                self.gateway.set_presence_pending(false);
                                self.show_presence().await
                            }
                        }
                    }
                }
                () = self.rpc_catchup.as_mut(), if self.waiting_for_rpc => {
                    self.waiting_for_rpc = false;
                    self.smtc_supersedes_rpc = true;
                    if self.waiting_for_smtc_timeline {
                        Ok(())
                    } else {
                        self.gateway.set_presence_pending(false);
                        self.show_presence().await
                    }
                }
                () = self.smtc_timeline_catchup.as_mut(), if self.waiting_for_smtc_timeline => {
                    self.waiting_for_smtc_timeline = false;
                    if self.waiting_for_rpc {
                        Ok(())
                    } else {
                        self.gateway.set_presence_pending(false);
                        self.show_presence().await
                    }
                }
                () = self.smtc_pause_catchup.as_mut(), if self.waiting_for_smtc_pause => {
                    self.waiting_for_smtc_pause = false;
                    self.gateway.set_presence_pending(false);
                    self.show_presence().await
                }
                () = activity_changed(&mut self.soundcloud_rpc_clients) => {
                    let count = *self.soundcloud_rpc_clients.borrow_and_update();
                    if count > 0 {
                        self.had_soundcloud_rpc_client = true;
                        Ok(())
                    } else if self.had_soundcloud_rpc_client {
                        self.waiting_for_smtc_pause = false;
                        self.last_soundcloud = None;
                        self.gateway.set_presence_pending(false);
                        self.show_presence().await
                    } else {
                        Ok(())
                    }
                }
                () = activity_changed(&mut self.disabled_games) => {
                    let soundcloud_disabled = crate::game_detection::custom_games::is_disabled(
                        &self.disabled_games.borrow_and_update(),
                        "SoundCloud",
                    );
                    if soundcloud_disabled && (self.last_soundcloud.is_some() || self.waiting_for_smtc_pause) {
                        self.waiting_for_smtc_pause = false;
                        self.last_soundcloud = None;
                        self.gateway.set_presence_pending(false);
                        self.show_presence().await
                    } else {
                        Ok(())
                    }
                }
                () = activity_changed(&mut self.late_soundcloud_artwork) => {
                    let late = self.late_soundcloud_artwork.borrow_and_update().clone();
                    let matches_current_music = self.shared.music_playback.as_ref().is_none_or(|music| {
                        late.as_deref()
                            .and_then(crate::activity::activity)
                            .is_some_and(|rpc| music.matches(&rpc))
                    });
                    if let (Some(late), Some(prev)) = (late, self.last_soundcloud.as_ref())
                        && matches_current_music
                        && late["application_id"] == prev["application_id"]
                        && late["details"] == prev["details"]
                        && late["state"] == prev["state"]
                    {
                        self.last_soundcloud = Some(late);
                        if self
                            .shared
                            .music_playback
                            .as_ref()
                            .is_some_and(|music| music.start_ms.is_none())
                        {
                            self.show_presence().await
                        } else {
                            Ok(())
                        }
                    } else {
                        Ok(())
                    }
                }
                () = activity_changed(presence_preview) => {
                    let preview = presence_preview.borrow_and_update().clone();
                    if let Some(sent) = preview.sent_presence.as_deref() {
                        self.shared.presence = sent.clone();
                        self.shared.lists.own_presence(&self.tracker, sent);
                    }
                    self.shared.snapshots.send_if_modified(|snapshot| {
                        if snapshot.presence_preview == preview {
                            return false;
                        }
                        Arc::make_mut(snapshot).presence_preview = preview;
                        true
                    });
                    Ok(())
                }
                () = self.away_changes.as_mut(), if self.away_change.is_some() => {
                    self.show_presence().await
                }
                () = self.quiets.as_mut(), if self.quiet.is_some() => {
                    // Published again, it waits for the next.
                    self.quiet = None;
                    self.publisher.changed();
                    Ok(())
                }
                () = self.mutes_end.as_mut(), if self.mute_end.is_some() => {
                    self.tracker.mark_persistent();
                    self.publisher.changed();
                    self.mutes_changed();
                    Ok(())
                }
                () = self.shared.lists.went_stale(), if self.shared.lists.unsent() => {
                    // The list on screen went stale without Discord sending it.
                    self.shared.lists.refresh(&mut self.gateway).await
                }
                Some(found) = self.previews.1.recv() => {
                    if self.tracker.put_previews(&found) {
                        self.publisher.changed();
                    }
                    Ok(())
                }
                () = self.acks.send_when_due(), if self.acks.waiting() => Ok(()),
                keys = self.streams.next_due(), if self.streams.waiting() => {
                    let mut result = Ok(());
                    for key in keys {
                        if let Err(error) = self.gateway.watch_stream(&key).await {
                            result = Err(error);
                            break;
                        }
                    }
                    result
                }
                () = self.join.timed_out(), if self.join.waiting() => Ok(()),
                event = self.gateway.next() => match event {
                    Ok(event) => self.event(event).await,
                    Err(error) => {
                        self.join.fail("Discord disconnected while joining voice.");
                        self.streams.fail("Discord disconnected while opening the stream.");
                        Err(error)
                    }
                },
            };
            if let Err(error) = done {
                return Ended::Failed(error);
            }
        }
    }

    /// Acts on a request from the handle; an error ends the session.
    async fn request(&mut self, request: Request) -> Result<()> {
        let gateway = &mut self.gateway;
        match request {
            Request::Relogin(token) => {
                if self.shared.api.token().as_str() == token {
                    gateway.relogin(&token);
                }
                Ok(())
            }
            Request::Reconnect => Err(anyhow!("reconnecting after network change")),
            Request::AccountUser(data) => {
                self.event(Dispatch {
                    event: Event::UserUpdate,
                    data,
                })
                .await
            }
            Request::Join {
                guild,
                channel,
                reply,
            } => {
                let sent = gateway
                    .update_voice_state(server(&guild), Some(&channel), true, false, false)
                    .await;
                self.join.start(guild, channel, reply);
                sent
            }
            Request::Leave { guild } => {
                // A call there on another client stays: no channel would
                // take it out of that one too.
                if !self.join.leave(&guild) && !self.tracker.in_voice_here(&guild) {
                    return Ok(());
                }
                gateway
                    .update_voice_state(server(&guild), None, false, false, false)
                    .await
            }
            Request::SelfState {
                guild,
                channel,
                mute,
                deaf,
                video,
            } => {
                gateway
                    .update_voice_state(server(&guild), Some(&channel), mute, deaf, video)
                    .await
            }
            // It opens once it lists, so it lists as on screen already.
            Request::OpenThread {
                guild,
                id,
                thread,
                beside,
            } => {
                if let Some(thread) = &thread {
                    self.tracker.put_thread(&guild, thread);
                }
                if beside {
                    self.tracker.beside(Some(&id));
                    self.shared.beside = Some((guild, id));
                } else {
                    self.tracker.view(&guild, Some(&id));
                    self.shared.viewing = Some((guild, id));
                }
                self.publisher.changed();
                Ok(())
            }
            Request::PutChannel { guild, channel } => {
                if self.tracker.put_channel(&guild, &channel) {
                    self.publisher.changed();
                }
                Ok(())
            }
            Request::Beside { guild, thread } => {
                if self.tracker.beside(thread.as_deref()) {
                    self.publisher.changed();
                }
                self.shared.beside = thread.map(|thread| (guild, thread));
                Ok(())
            }
            Request::View { guild, channel } => {
                self.shared.viewing = channel.clone().map(|channel| (guild.clone(), channel));
                let threads = self.tracker.view(&guild, channel.as_deref());
                let channel = channel.map(|channel| self.tracker.listed_channel(&guild, channel));
                let listed = self
                    .shared
                    .lists
                    .view(&self.tracker, gateway, guild, channel)
                    .await?;
                if listed || threads {
                    self.publisher.changed();
                }
                Ok(())
            }
            Request::MemberRange {
                guild,
                channel,
                start,
                end,
            } => {
                let channel = self.tracker.listed_channel(&guild, channel);
                self.shared
                    .lists
                    .member_range(&self.tracker, gateway, &guild, &channel, start, end)
                    .await?;
                Ok(())
            }
            Request::MarkRead {
                guild,
                channel,
                sync,
            } => {
                if let Some(message) = self.tracker.unreads.mark_read(&guild, &channel) {
                    self.tracker.mark_persistent();
                    self.publisher.changed();
                    if sync {
                        self.acks.read(channel, message);
                    }
                }
                Ok(())
            }
            Request::MarkUnread {
                channel,
                before_message,
                sync,
            } => {
                self.acks.cancel(&channel);
                if let Ok(before) = before_message.parse::<u64>() {
                    self.tracker.unreads.mark_unread(&channel, before);
                    self.tracker.mark_persistent();
                    self.publisher.changed();
                }
                if sync {
                    let api = self.shared.api.clone();
                    tokio::spawn(async move {
                        if let Err(error) = api.ack_manual(&channel, &before_message, 0).await {
                            tracing::warn!(%error, "could not mark a Discord channel unread");
                        }
                    });
                }
                Ok(())
            }
            Request::GoLive {
                guild,
                channel,
                reply,
            } => {
                self.streams
                    .go_live(gateway, &self.tracker, guild, channel, reply)
                    .await
            }
            Request::Watch {
                stream_key,
                reset,
                reply,
            } => {
                self.streams
                    .watch(gateway, &self.tracker, stream_key, reset, reply)
                    .await
            }
            Request::EndStream { stream_key } => {
                self.tracker.forget_stream(&stream_key);
                self.streams.end(gateway, &stream_key).await
            }
            Request::PauseStream { stream_key, paused } => {
                gateway.pause_stream(&stream_key, paused).await
            }
            Request::CustomStatus(custom) => {
                // The settings update that follows says the same; this
                // shows it without waiting.
                if self.tracker.custom_status != custom {
                    self.tracker.custom_status = custom;
                    self.tracker.mark_persistent();
                }
                self.publisher.changed();
                self.custom_status_changed();
                self.show_presence().await
            }
            Request::Place {
                guild,
                placements,
                reply,
            } => {
                let was = self.tracker.place(&guild, &placements);
                if let Some(reply) = reply {
                    let _ = reply.send(was);
                }
                self.publisher.changed();
                Ok(())
            }
            Request::Status(status) => {
                if self.tracker.status != status {
                    self.tracker.status = status;
                    self.tracker.mark_persistent();
                }
                self.publisher.changed();
                self.show_presence().await
            }
            Request::Inactive(since, show_idle) => {
                self.shared.inactive = since.map(|since| (since, show_idle));
                self.show_presence().await
            }
            Request::MusicPlayback(playback) => {
                let same_running_track = playback
                    .as_ref()
                    .zip(self.shared.music_playback.as_ref())
                    .is_some_and(|(next, previous)| {
                        previous.soundcloud_source
                            && previous.start_ms.is_some()
                            && next.title == previous.title
                            && next.artist == previous.artist
                    });
                self.shared.music_playback = playback;
                self.waiting_for_smtc_pause = false;
                let Some(music) = self.shared.music_playback.as_ref() else {
                    self.smtc_supersedes_rpc = false;
                    self.waiting_for_rpc = false;
                    self.waiting_for_smtc_timeline = false;
                    self.gateway.set_presence_pending(false);
                    return self.show_presence().await;
                };
                let soundcloud_rpc_alive = *self.soundcloud_rpc_clients.borrow() > 0;
                let (rpc_is_soundcloud, rpc_matches, rpc_has_end) = {
                    let act_ref = self.shared.activity.borrow();
                    let is_sc = act_ref.as_deref().is_some_and(|act| {
                        act["name"]
                            .as_str()
                            .is_some_and(|n| n.eq_ignore_ascii_case("SoundCloud"))
                            && act["type"] == 2
                    });
                    let matches = is_sc
                        && act_ref
                            .as_deref()
                            .and_then(crate::activity::activity)
                            .is_some_and(|rpc| music.matches(&rpc));
                    let has_end = act_ref
                        .as_deref()
                        .is_some_and(|act| act["timestamps"]["end"].is_u64());
                    (is_sc, matches, has_end)
                };
                let await_rpc = self.tracker.show_game
                    && music.soundcloud_source
                    && music.start_ms.is_some()
                    && !music.title.trim().is_empty()
                    && (soundcloud_rpc_alive || rpc_is_soundcloud)
                    && !rpc_matches;
                if rpc_matches {
                    self.smtc_supersedes_rpc = false;
                    self.waiting_for_rpc = false;
                } else if !await_rpc && music.soundcloud_source && rpc_is_soundcloud {
                    self.smtc_supersedes_rpc = true;
                }
                // When a SoundCloud RPC client is active, RPC owns track metadata/artwork
                // while SMTC supplies timeline/pause/seek; wake immediately once RPC arrives.
                if await_rpc && !same_running_track {
                    self.smtc_supersedes_rpc = false;
                    self.waiting_for_rpc = true;
                    self.rpc_catchup
                        .as_mut()
                        .reset(Instant::now() + RPC_CATCHUP);
                }
                let await_timeline = self.tracker.show_game
                    && music.start_ms.is_some()
                    && music.duration_ms == 0
                    && !music.title.trim().is_empty()
                    && !(rpc_matches && rpc_has_end);
                if await_timeline {
                    if !same_running_track || !self.waiting_for_smtc_timeline {
                        self.waiting_for_smtc_timeline = true;
                        self.smtc_timeline_catchup
                            .as_mut()
                            .reset(Instant::now() + SMTC_TIMELINE_CATCHUP);
                    }
                } else {
                    self.waiting_for_smtc_timeline = false;
                }
                if (await_rpc && self.waiting_for_rpc) || self.waiting_for_smtc_timeline {
                    self.gateway.set_presence_pending(true);
                    Ok(())
                } else {
                    self.waiting_for_rpc = false;
                    self.gateway.set_presence_pending(false);
                    self.show_presence().await
                }
            }
            Request::CustomActivity(custom) => {
                if self.shared.custom_activity != custom {
                    self.shared.custom_activity = custom;
                    self.waiting_for_rpc = false;
                    self.waiting_for_smtc_timeline = false;
                    self.waiting_for_smtc_pause = false;
                    self.gateway.set_presence_pending(false);
                    self.show_presence().await
                } else {
                    Ok(())
                }
            }
            Request::ShowGame(shown) => {
                // As with the status, the settings update that follows agrees.
                if self.tracker.show_game != shown {
                    self.tracker.show_game = shown;
                    self.tracker.mark_persistent();
                }
                if !shown {
                    self.waiting_for_rpc = false;
                    self.waiting_for_smtc_timeline = false;
                    self.waiting_for_smtc_pause = false;
                    self.smtc_supersedes_rpc = false;
                    self.last_soundcloud = None;
                    self.gateway.set_presence_pending(false);
                }
                self.publisher.changed();
                self.show_presence().await
            }
            Request::Session(reply) => {
                let _ = reply.send(self.tracker.session.clone());
                Ok(())
            }
            Request::Soundboard { guilds } => gateway.request_soundboard_sounds(&guilds).await,
            Request::Search {
                guild,
                query,
                reply,
            } => self.searches.start(gateway, &guild, &query, reply).await,
            Request::Members {
                guild,
                users,
                reply,
            } => {
                // Discord answers at most 100 users per request; a reply
                // waits for the first hundred.
                let mut chunks = users.chunks(100);
                if let (Some(reply), Some(users)) = (reply, chunks.next()) {
                    self.searches.members(gateway, &guild, users, reply).await?;
                }
                for users in chunks {
                    gateway.request_members(&guild, users, None).await?;
                }
                Ok(())
            }
            Request::SafetyUpdated => {
                self.publisher
                    .publish(&mut self.tracker, &self.shared.lists, &self.shared.safety);
                Ok(())
            }
        }
    }

    /// Gives an answer only this account sees the server of its channel,
    /// which Discord may leave off it, so it isn't taken for a DM's.
    fn place_ephemeral(&self, dispatch: &mut Dispatch) {
        let data = &mut dispatch.data;
        if !matches!(dispatch.event, Event::MessageCreate | Event::MessageUpdate)
            || !data["guild_id"].is_null()
            || data["flags"].as_u64().unwrap_or_default() & message::EPHEMERAL == 0
        {
            return;
        }
        let channel = data["channel_id"].as_str().unwrap_or_default();
        let guild = self
            .tracker
            .servers
            .iter()
            .find(|server| server.channel(channel).is_some())
            .map(|server| Value::from(server.id.as_str()));
        if let (Some(guild), Some(data)) = (guild, data.as_object_mut()) {
            data.insert("guild_id".into(), guild);
        }
    }

    /// Takes in a dispatched event; an error ends the session.
    async fn event(&mut self, mut dispatch: Dispatch) -> Result<()> {
        self.place_ephemeral(&mut dispatch);
        let (event, data) = (&dispatch.event, &dispatch.data);
        if *event == Event::StreamDelete
            && let Some(watch_key) = self.streams.take_reset_delete(data)
        {
            if let Some(key) = watch_key {
                self.tracker.apply(event, data);
                self.gateway.watch_stream(&key).await?;
            }
            return Ok(());
        }
        // A server update that no join or stream waits for moves one
        // under way.
        let awaited = match event {
            Event::VoiceServerUpdate => self.join.awaits(data),
            Event::StreamServerUpdate => self.streams.awaits(data),
            _ => true,
        };
        self.join.apply(&self.tracker, &dispatch);
        // Whether the tracker already took this event in, and changed.
        let mut applied = None;
        match event {
            Event::UserNoteUpdate => {
                if let Some(user) = data["id"].as_str() {
                    super::keep_note(
                        &self.shared.notes,
                        user,
                        data["note"].as_str().unwrap_or_default(),
                    );
                }
            }
            Event::ContentInventoryInboxStale => {
                let _ = self.shared.live.send(Live::ActivityFeedStale {
                    refresh_after_ms: data["refresh_after_ms"].as_u64(),
                });
            }
            Event::PresenceUpdate => {
                self.shared.lists.presence(&self.tracker, data);
                if let Some(user) = data["user"]["id"].as_str() {
                    let presence = super::tracker::parse_known(data);
                    self.shared
                        .presences
                        .write()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .insert(user, presence.clone());
                    let _ = self.shared.live.send(Live::Presence {
                        user: user.to_owned(),
                        presence,
                    });
                }
            }
            Event::GuildDelete => {
                if data["unavailable"].as_bool() != Some(true)
                    && let Some(guild) = data["id"].as_str()
                {
                    self.shared.lists.guild_deleted(guild);
                }
            }
            Event::GuildMemberListUpdate => {
                if self.shared.lists.update(&self.tracker, data) {
                    self.publisher.changed();
                }
            }
            Event::GuildMembersChunk | Event::RateLimited => {
                applied = self.searches.answer(&mut self.tracker, &dispatch);
            }
            _ => {}
        }
        // Parsed once, for the timeline and for a notification.
        let message = matches!(event, Event::MessageCreate | Event::MessageUpdate)
            .then(|| message::parse(data))
            .flatten();
        let (me, session) = (&self.tracker.me, self.tracker.session.as_deref());
        if *event == Event::Resumed {
            self.shared.send_live(Live::GatewayResumed);
            self.shared
                .lists
                .refresh_channel_info(&mut self.gateway, true)
                .await?;
        }
        for live in live_events(
            me,
            session,
            &self.shared.names,
            event,
            data,
            message.as_ref(),
        ) {
            self.shared.send_live(live);
        }
        // A message request shows its latest message.
        let previewed = match (event, &message) {
            (Event::MessageCreate | Event::MessageUpdate, Some(message)) => {
                self.tracker.preview(message)
            }
            (Event::MessageDelete, _) => self.tracker.unpreview(
                data["channel_id"].as_str().unwrap_or_default(),
                data["id"].as_str().unwrap_or_default(),
            ),
            _ => false,
        };
        if previewed {
            self.publisher.changed();
        }
        if *event == Event::MessageCreate
            && self.tracker.notifies(data)
            && let Some(message) = message
        {
            let guild = data["guild_id"].as_str().map(str::to_owned);
            let _ = self.shared.live.send(Live::Notify { guild, message });
        }
        if applied.unwrap_or_else(|| self.tracker.apply(event, data)) {
            self.publisher.changed();
            self.ask_previews();
        }
        if *event == Event::ReadySupplemental
            && let Some(guild) = self.shared.lists.active_guild().map(str::to_owned)
            && self.tracker.guild_has_unconfirmed_voice(&guild)
        {
            self.shared
                .lists
                .refresh_channel_info(&mut self.gateway, true)
                .await?;
        }
        // Names took the change in, so what shows the member follows; and
        // this account's messages its new display name and avatar.
        if matches!(event, Event::GuildMemberUpdate | Event::GuildMemberRemove) {
            self.shared.lists.member_changed(&self.tracker, data);
            let _ = self.shared.live.send(Live::Names);
        }
        if *event == Event::UserUpdate {
            self.shared.lists.user_changed(&self.tracker, data);
            let _ = self.shared.live.send(Live::Names);
            if needs_safety_hub(self.tracker.user_flags) {
                spawn_safety_hub(
                    self.shared.api.clone(),
                    self.shared.safety.clone(),
                    self.shared.snapshots.clone(),
                    self.tracker.user_flags,
                );
            }
        }
        if !awaited && let Some(moved) = self.tracker.moved(event, data) {
            self.shared.send_live(moved);
        }
        if *event == Event::UserGuildSettingsUpdate {
            self.mutes_changed();
        }
        if *event == Event::UserSettingsProtoUpdate {
            self.custom_status_changed();
            self.show_presence().await?;
        }
        self.shared.lists.group_event(&self.tracker, &dispatch);
        if self.streams.waiting() {
            if event.is_stream() {
                self.streams.apply(&self.tracker, &dispatch);
            } else if *event == Event::VoiceStateUpdate {
                // This account's voice session may be what a stream waited for.
                self.streams.voice_changed(&self.tracker);
            }
        }
        Ok(())
    }

    /// Sends the gateway this session's presence when it changed, and
    /// waits for the next time being away changes it.
    /// Asks Discord for the latest message of each message request that
    /// shows none, 25 at a time, as its requests list does.
    fn ask_previews(&mut self) {
        let wanted = self.tracker.previews_wanted();
        if wanted.is_empty() {
            return;
        }
        let (api, found) = (self.shared.api.clone(), self.previews.0.clone());
        tokio::spawn(async move {
            for channels in wanted.chunks(25) {
                match api.request_previews(channels).await {
                    Ok(answer) => {
                        let _ = found.send(answer);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not load message requests' messages");
                    }
                }
            }
        });
    }

    async fn show_presence(&mut self) -> Result<()> {
        let (away, next) = Away::after(
            self.shared.inactive.map(|(since, _)| since),
            self.tracker.afk_timeout,
            self.shared.inactive.is_some_and(|(_, show_idle)| show_idle),
            now_ms(),
        );
        self.away_change = next;
        self.away_changes
            .as_mut()
            .reset(Instant::now() + until(next));
        let mut presence = self.tracker.own_presence(away);
        let activity = self.shared.activity.borrow_and_update().clone();
        let activity = activity.filter(|_| self.tracker.show_game);
        let rpc_client_alive = activity.is_some()
            || !self.had_soundcloud_rpc_client
            || *self.soundcloud_rpc_clients.borrow() > 0;
        let soundcloud_enabled = self.tracker.show_game
            && rpc_client_alive
            && !crate::game_detection::custom_games::is_disabled(
                &self.disabled_games.borrow(),
                "SoundCloud",
            );
        let activity = if soundcloud_enabled {
            crate::own_activity::soundcloud_on_pause(
                activity,
                &mut self.last_soundcloud,
                self.shared.music_playback.as_ref(),
            )
        } else {
            if self.waiting_for_smtc_pause {
                self.waiting_for_smtc_pause = false;
                self.gateway.set_presence_pending(false);
            }
            self.last_soundcloud = None;
            activity
        };
        let used_custom = crate::own_activity::merge_with_custom(
            &mut presence,
            activity.as_deref(),
            self.shared.music_playback.as_ref(),
            self.shared
                .custom_activity
                .as_ref()
                .filter(|_| self.tracker.show_game),
            self.smtc_supersedes_rpc && !self.waiting_for_rpc && !self.waiting_for_smtc_timeline,
        );
        let shown_activity = presence["activities"]
            .as_array()
            .and_then(|list| list.iter().find(|item| item["type"] != 4));
        self.show_playing(shown_activity, used_custom, activity.as_ref());
        let mut clean = presence.clone();
        let artwork_pending = crate::gateway::take_artwork_pending(&mut clean);
        let effective_changed =
            !crate::own_activity::same_effective_presence(&self.queued_presence, &clean);
        let pending_changed = self.queued_artwork_pending != artwork_pending;
        if effective_changed
            || pending_changed
            || (artwork_pending && self.queued_presence != clean)
        {
            if let Some(track) = crate::gateway::soundcloud_track(&clean) {
                tracing::debug!(target: "yapfast_media",
                    input_corr_id = self.shared.music_playback.as_ref().map(|music| crate::own_activity::trace_track(&music.title)),
                    corr_id = track["details"].as_str().map(crate::own_activity::trace_track),
                    paused = crate::own_activity::is_paused_state(track["state"].as_str()),
                    has_cover = crate::gateway::soundcloud_cover(track),
                    "Discord activity selected");
            }
            self.gateway.update_presence(presence).await?;
            self.queued_presence = clean;
            self.queued_artwork_pending = artwork_pending;
        }
        Ok(())
    }

    /// Runs or stops what finds the game as the settings say, and shows the
    /// game played.
    fn show_playing(
        &mut self,
        activity: Option<&Value>,
        used_custom: bool,
        input: Option<&Arc<Value>>,
    ) {
        let shown = self.tracker.show_game;
        self.shared.show_game.send_if_modified(|old| {
            let changed = *old != shown;
            *old = shown;
            changed
        });
        let mut playing =
            activity.and_then(|item| crate::own_activity::Playing::of_own(item, used_custom));
        if !used_custom
            && let (Some(raw), Some(shown), Some(row)) = (input, activity, playing.as_mut())
            && crate::activity::music_integration(&row.name)
        {
            row.rpc_timing = self.shared.api.rpc_observations.selected(raw, shown);
        }
        if self.tracker.playing.as_deref() != playing.as_ref() {
            self.tracker.playing = playing.map(Arc::new);
            self.publisher.changed();
        }
    }

    /// Waits for the custom status as it is now to end by itself.
    fn custom_status_changed(&mut self) {
        self.status_ends
            .as_mut()
            .reset(Instant::now() + status_left(&self.tracker));
    }
}

/// A stopped activity bridge must not spin the session loop.
async fn activity_changed<T>(activity: &mut watch::Receiver<T>) {
    if activity.changed().await.is_ok() {
        return;
    }
    std::future::pending::<()>().await;
}

impl Session<'_> {
    /// Waits for the soonest mute in force now to end. The wait is set
    /// again even for the same end, since one that elapsed would otherwise
    /// end at once each time it's polled.
    fn mutes_changed(&mut self) {
        self.mute_end = self.tracker.unreads.next_mute_end();
        self.mutes_end
            .as_mut()
            .reset(Instant::now() + until(self.mute_end));
    }
}

impl Session<'_> {
    /// Waits for the next thread to go quiet or timeout to end, once a
    /// snapshot is out. The wait is set only when its end moves.
    fn quiets_changed(&mut self) {
        let quiet = self.tracker.next_quiet(now_ms());
        if quiet != self.quiet {
            self.quiet = quiet;
            self.quiets.as_mut().reset(Instant::now() + until(quiet));
        }
    }
}

/// How long until `at`, in Unix milliseconds; long when there's no `at`.
fn until(at: Option<u64>) -> Duration {
    at.map_or(Duration::from_secs(86_400 * 365), |at| {
        Duration::from_millis(at.saturating_sub(now_ms()))
    })
}

/// How long until the custom status ends by itself; long when it doesn't.
fn status_left(tracker: &Tracker) -> Duration {
    tracker
        .custom_status
        .as_ref()
        .and_then(|custom| custom.expires_at_ms)
        .map_or(Duration::from_secs(86_400 * 365), |at| {
            Duration::from_millis(at.saturating_sub(now_ms()))
        })
}

/// Whether passive `user.flags` indicate a safety notice or restriction that
/// warrants checking `/safety-hub/@me` for human-readable details.
fn needs_safety_hub(user_flags: u64) -> bool {
    user_flags
        & (crate::safety::HAS_UNREAD_URGENT_MESSAGES
            | crate::safety::QUARANTINED
            | crate::safety::DISABLED
            | crate::safety::DISABLED_SUSPICIOUS_ACTIVITY)
        != 0
}

fn spawn_safety_hub(
    api: Arc<Api>,
    safety: Arc<Mutex<SafetyState>>,
    snapshots: watch::Sender<Arc<Snapshot>>,
    user_flags: u64,
) {
    let now = std::time::Instant::now();
    {
        let mut guard = safety
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .last_hub_fetch
            .is_some_and(|at| now.saturating_duration_since(at) < SAFETY_HUB_COOLDOWN)
        {
            return;
        }
        guard.last_hub_fetch = Some(now);
    }
    tokio::spawn(async move {
        match api.safety_hub().await {
            Ok(value) => {
                let parsed = crate::safety::parse_hub(&value, now_ms());
                {
                    let mut guard = safety
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.override_restriction = parsed;
                }
                snapshots.send_modify(|snapshot| {
                    let snapshot = Arc::make_mut(snapshot);
                    snapshot.restriction = crate::safety::from_user_flags(user_flags);
                    apply_safety_state(snapshot, &safety);
                });
            }
            Err(error) => {
                tracing::debug!(%error, "safety hub background fetch failed");
            }
        }
    });
}
