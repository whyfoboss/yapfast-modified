//! Discord's main gateway, as a user client: identify, heartbeats, and
//! dispatched events. Voice media goes through the voice connection
//! (`voice_connection.rs`); this only carries the voice state and voice server
//! details it needs to connect.
//!
//! A lost connection resumes the session where it can, as Discord asks of
//! every client: Yapfast connects to the session's resume address, sends RESUME
//! with the last sequence number, and Discord replays what was missed. A new
//! IDENTIFY, which Discord limits, follows only when Discord won't resume,
//! and [`Reconnects`] spaces those out and caps them. Yapfast also keeps under
//! Discord's limit on what a connection sends, in the connection's own task,
//! so commands held back don't hold back the heartbeats.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_tungstenite::tungstenite::{
    Message,
    client::IntoClientRequest,
    http::{HeaderValue, header},
    protocol::frame::coding::CloseCode,
};

use crate::{client, event::Event, member_list, websocket};

const URL: &str = "wss://gateway.discord.gg";
/// What the web client asks of the gateway: JSON, compressed as one zlib
/// stream for the whole connection.
const QUERY: &str = "/?encoding=json&v=9&compress=zlib-stream";
/// The capability bits the web client sends, as used by mautrix-discord.
const CAPABILITIES: u64 = 1734653;

const DISPATCH: u64 = 0;
const HEARTBEAT: u64 = 1;
const IDENTIFY: u64 = 2;
const PRESENCE_UPDATE: u64 = 3;
const VOICE_STATE_UPDATE: u64 = 4;
const RESUME: u64 = 6;
const RECONNECT: u64 = 7;
const REQUEST_GUILD_MEMBERS: u64 = 8;
const INVALID_SESSION: u64 = 9;
const HELLO: u64 = 10;
const HEARTBEAT_ACK: u64 = 11;
const STREAM_CREATE: u64 = 18;
const STREAM_DELETE: u64 = 19;
const STREAM_WATCH: u64 = 20;
const STREAM_SET_PAUSED: u64 = 22;
const REQUEST_SOUNDBOARD_SOUNDS: u64 = 31;
const GUILD_SUBSCRIPTIONS_BULK: u64 = 37;
const REQUEST_CHANNEL_INFO: u64 = 43;

/// Discord closed the gateway, with its close code.
#[derive(Debug)]
pub struct Closed {
    pub code: u16,
    pub reason: String,
}

impl Closed {
    /// Close codes after which reconnecting with the same token can't help.
    pub fn is_final(&self) -> bool {
        // Authentication failed, invalid shard, sharding required, invalid
        // API version, invalid intents, disallowed intents.
        matches!(self.code, 4004 | 4010 | 4011 | 4012 | 4013 | 4014)
    }
}

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Discord closed the gateway: {} {}",
            self.code, self.reason
        )
    }
}

impl std::error::Error for Closed {}

impl Closed {
    /// Close codes after which the session can't resume: an unknown sequence
    /// number, or a session that timed out.
    fn ends_session(&self) -> bool {
        self.is_final() || matches!(self.code, 4007 | 4009)
    }
}

/// Discord ended the session, so the next connection must identify again.
#[derive(Debug)]
pub struct Invalidated;

impl std::fmt::Display for Invalidated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Discord ended the gateway session")
    }
}

impl std::error::Error for Invalidated {}

/// Discord allows 120 gateway commands a minute on a connection; Yapfast keeps
/// a margin for heartbeats.
const SEND_LIMIT: usize = 110;
const SEND_WINDOW: Duration = Duration::from_secs(60);
/// Discord allows 5 presence updates in 20 seconds, which the web client
/// keeps to.
const PRESENCE_LIMIT: usize = 5;

/// How long [`PRESENCE_LIMIT`] updates take: Discord's 20 seconds, or 300 ms
/// in unit tests and against the test server, which has no such limit, so
/// that tests changing the status don't wait out Discord's.
fn presence_window() -> Duration {
    if cfg!(test) {
        Duration::from_secs(2)
    } else if client::test_server().is_some() {
        Duration::from_millis(300)
    } else {
        Duration::from_secs(20)
    }
}
/// The longest Yapfast holds back member requests for a server when Discord
/// asks it to wait.
const MEMBERS_HELD: Duration = Duration::from_secs(5 * 60);
/// How many times a lost connection tries to resume before Yapfast identifies
/// again.
const RESUME_TRIES: u32 = 3;
/// A resume that didn't hold waits this long, doubled with each try so far,
/// and up to this long more, before the next.
#[cfg(not(test))]
const RESUME_WAIT: Duration = Duration::from_secs(1);
#[cfg(test)]
const RESUME_WAIT: Duration = Duration::from_millis(10);
/// How long opening a connection, Discord's HELLO, or sending may take before
/// Yapfast gives up on the connection.
#[cfg(not(test))]
const IO_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// The first wait before connecting again, which doubles with each session
/// that fails, up to [`LAST_RETRY`].
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// A session up this long counts as working, and the wait starts over.
const STABLE: Duration = Duration::from_secs(60);
/// The most IDENTIFYs Yapfast sends in [`IDENTIFY_WINDOW`]. Discord flags
/// accounts that keep identifying, so Yapfast stops rather than go past this.
const IDENTIFY_LIMIT: usize = 10;
const IDENTIFY_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Yapfast sent [`IDENTIFY_LIMIT`] IDENTIFYs within the hour, and stopped.
#[derive(Debug)]
pub struct TooManyIdentifies;

impl std::fmt::Display for TooManyIdentifies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Yapfast started too many Discord gateway sessions within the hour")
    }
}

impl std::error::Error for TooManyIdentifies {}

/// When to connect again after a session ends, so a session that keeps
/// failing doesn't identify over and over.
pub struct Reconnects {
    /// The wait before the next connection, before its jitter.
    retry: Duration,
    /// When the IDENTIFYs of the last [`IDENTIFY_WINDOW`] went.
    identifies: VecDeque<Instant>,
}

impl Default for Reconnects {
    fn default() -> Self {
        Self {
            retry: FIRST_RETRY,
            identifies: VecDeque::new(),
        }
    }
}

impl Reconnects {
    /// Counts an IDENTIFY about to go, or refuses it past [`IDENTIFY_LIMIT`].
    fn identify(&mut self, now: Instant) -> Result<()> {
        while self
            .identifies
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= IDENTIFY_WINDOW)
        {
            self.identifies.pop_front();
        }
        if self.identifies.len() >= IDENTIFY_LIMIT {
            return Err(TooManyIdentifies.into());
        }
        self.identifies.push_back(now);
        Ok(())
    }

    /// How long to wait before connecting again, after a session that was up
    /// for `up`, or never connected, ended with `error`. Waits double until a
    /// session stays up for [`STABLE`], spread so clients don't return
    /// together.
    pub fn wait(&mut self, error: &anyhow::Error, up: Option<Duration>) -> Duration {
        if up.is_some_and(|up| up >= STABLE) {
            self.retry = FIRST_RETRY;
        }
        let mut wait = self.retry.mul_f64(rand::random_range(0.5..1.0));
        if error.downcast_ref::<Invalidated>().is_some() {
            // Discord asks for a random wait of one to five seconds after it
            // ends a session; longer when it keeps ending them.
            wait = wait.max(Duration::from_millis(rand::random_range(1_000..5_000)));
        }
        self.retry = (self.retry * 2).min(LAST_RETRY);
        wait
    }
}

/// A dispatched event, its name parsed once as it arrives.
pub struct Dispatch {
    pub event: Event,
    pub data: Value,
}

/// A command for the connection's task.
enum Command {
    Send(u64, Value),
    /// Marks that a local activity change is waiting to be sent.
    MarkPending(bool),
    /// Close the connection, which ends the session.
    Close,
}

/// The gateway session. Its connection runs in a task of its own, which
/// keeps up the heartbeats and resumes a lost connection, while commands
/// wait their turn under Discord's send limit.
pub struct Gateway {
    token: std::sync::Arc<std::sync::RwLock<String>>,
    presence_preview: watch::Receiver<PresencePreview>,
    commands: mpsc::UnboundedSender<Command>,
    /// Dispatched events, and last, the error that ended the session.
    events: mpsc::UnboundedReceiver<Result<Dispatch>>,
    task: JoinHandle<()>,
    /// Servers whose members Discord said Yapfast asked about too often, with
    /// when it may ask again.
    members_held: HashMap<String, Instant>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

type Socket = crate::websocket::Socket;

/// Opens a gateway connection to `url`, as the web client does.
async fn open(url: &str) -> Result<Socket> {
    let mut request = url.into_client_request()?;
    let headers = request.headers_mut();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(client::user_agent()),
    );
    headers.insert(
        header::ORIGIN,
        HeaderValue::from_static("https://discord.com"),
    );
    let (socket, _) = timeout(IO_TIMEOUT, websocket::connect(request))
        .await
        .context("Discord's gateway didn't answer")?
        .context("could not reach Discord's gateway")?;
    Ok(socket)
}

impl Gateway {
    /// Connects and identifies with `presence`, see
    /// [`crate::settings::presence`], returning the gateway and the READY
    /// payload. Refuses with [`TooManyIdentifies`] when `reconnects` has
    /// identified too often.
    pub async fn connect(
        token: &str,
        presence: Value,
        reconnects: &mut Reconnects,
    ) -> Result<(Self, Value)> {
        Self::connect_with_versions(token, presence, HashMap::new(), reconnects).await
    }

    /// Connects and identifies with `presence` and cached `guild_versions` so
    /// Discord can omit unchanged guild payloads from `READY`.
    pub async fn connect_with_versions(
        token: &str,
        presence: Value,
        guild_versions: HashMap<String, String>,
        reconnects: &mut Reconnects,
    ) -> Result<(Self, Value)> {
        let url = match client::test_server() {
            Some(server) => {
                let server = server
                    .replacen("https://", "wss://", 1)
                    .replacen("http://", "ws://", 1);
                format!("{server}{QUERY}")
            }
            None => format!("{URL}{QUERY}"),
        };
        let limiter = Limiter::new(SEND_LIMIT, SEND_WINDOW);
        Self::connect_to_with_versions(&url, token, presence, guild_versions, reconnects, limiter)
            .await
    }

    #[cfg_attr(not(test), allow(dead_code))]
    async fn connect_to(
        url: &str,
        token: &str,
        presence: Value,
        reconnects: &mut Reconnects,
        limiter: Limiter,
    ) -> Result<(Self, Value)> {
        Self::connect_to_with_versions(url, token, presence, HashMap::new(), reconnects, limiter)
            .await
    }

    async fn connect_to_with_versions(
        url: &str,
        token: &str,
        mut presence: Value,
        guild_versions: HashMap<String, String>,
        reconnects: &mut Reconnects,
        limiter: Limiter,
    ) -> Result<(Self, Value)> {
        let _ = take_artwork_pending(&mut presence);
        let started = Instant::now();
        let (preview, presence_preview) = watch::channel(PresencePreview::default());
        let credential = std::sync::Arc::new(std::sync::RwLock::new(token.to_owned()));
        let mut connection = Connection {
            preview,
            external_pending: false,
            socket: open(url).await?,
            inflater: Inflater::default(),
            sequence: None,
            interval: Duration::from_secs(40),
            next_heartbeat: Instant::now(),
            acked: true,
            token: credential.clone(),
            session_id: None,
            resume_url: None,
            limiter,
            presences: Limiter::new(PRESENCE_LIMIT, presence_window()),
            presence: None,
            last_presence: None,
            confirmed_presence: None,
            server_confirmed: false,
            awaiting_confirm: false,
            last_op3_written: None,
            timing: PresenceTiming::default(),
            resumes: 0,
        };
        connection.greeted().await?;
        tracing::debug!(target: "yapfast_startup", ms = started.elapsed().as_millis() as u64, "Discord gateway greeted");
        reconnects.identify(Instant::now())?;
        let identify = json!({
            "token": token,
            "capabilities": CAPABILITIES,
            "properties": client::properties(),
            "presence": presence,
            "compress": false,
            "client_state": {"guild_versions": guild_versions},
        });
        connection.write(IDENTIFY, &identify).await?;
        connection.last_presence = identify.get("presence").cloned();

        let (commands, commands_received) = mpsc::unbounded_channel();
        let (events_sent, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(connection.run(commands_received, events_sent));
        let mut gateway = Self {
            token: credential,
            presence_preview,
            commands,
            events,
            task,
            members_held: HashMap::new(),
        };
        loop {
            let event = gateway.next().await?;
            if event.event == Event::Ready {
                tracing::debug!(target: "yapfast_startup", ms = started.elapsed().as_millis() as u64, "Discord gateway ready");
                return Ok((gateway, event.data));
            }
        }
    }

    /// The next resume uses the credential returned by Discord's REST API.
    pub(crate) fn relogin(&self, token: &str) {
        set_token(&self.token, token);
    }

    /// Queues a command, which goes when Discord's send limit allows,
    /// after resuming the session if the connection was lost.
    async fn send(&mut self, op: u64, data: Value) -> Result<()> {
        if self.commands.send(Command::Send(op, data)).is_ok() {
            return Ok(());
        }
        Err(self.ended().await)
    }

    /// The error that ended the session, once its task stopped.
    async fn ended(&mut self) -> anyhow::Error {
        while let Some(event) = self.events.recv().await {
            if let Err(error) = event {
                return error;
            }
        }
        anyhow!("the Discord gateway connection stopped")
    }

    pub(crate) fn presence_preview(&self) -> watch::Receiver<PresencePreview> {
        self.presence_preview.clone()
    }

    pub(crate) fn set_presence_pending(&self, pending: bool) {
        let _ = self.commands.send(Command::MarkPending(pending));
    }

    /// Tells Discord this session's status and activities.
    pub async fn update_presence(&mut self, presence: Value) -> Result<()> {
        self.send(PRESENCE_UPDATE, presence).await
    }

    /// Join a voice channel, or leave voice with `channel_id` set to `None`.
    /// Sending it again in the same channel only changes the mute and deafen
    /// state others see.
    pub async fn update_voice_state(
        &mut self,
        guild_id: Option<&str>,
        channel_id: Option<&str>,
        self_mute: bool,
        self_deaf: bool,
        self_video: bool,
    ) -> Result<()> {
        self.send(
            VOICE_STATE_UPDATE,
            json!({
                "guild_id": guild_id,
                "channel_id": channel_id,
                "self_mute": self_mute,
                "self_deaf": self_deaf,
                "self_video": self_video,
            }),
        )
        .await
    }

    /// Subscribes to a server while one of its channels is on screen, as the
    /// web client does. Large servers send their messages only to subscribers.
    /// With `channel`, Discord also sends that channel's member list, its
    /// first [`member_list::ROWS`] rows, as GUILD_MEMBER_LIST_UPDATE.
    pub async fn subscribe(&mut self, guild_id: &str, channel: Option<&str>) -> Result<()> {
        match channel {
            Some(channel) => {
                self.subscribe_ranges(guild_id, channel, &[(0, member_list::ROWS - 1)])
                    .await
            }
            None => self.subscribe_channels(guild_id, None).await,
        }
    }

    /// Subscribes to up to three `[start, end]` member-list row slices for `channel`.
    pub async fn subscribe_ranges(
        &mut self,
        guild_id: &str,
        channel: &str,
        ranges: &[(usize, usize)],
    ) -> Result<()> {
        let mut clean: Vec<[usize; 2]> = ranges
            .iter()
            .copied()
            .filter(|(start, end)| start <= end && *end < member_list::MAX_ROWS)
            .map(|(start, end)| [start, end])
            .collect();
        clean.sort_unstable();
        clean.dedup();
        clean.truncate(3);
        if clean.is_empty() {
            clean.push([0, member_list::ROWS - 1]);
        }
        self.subscribe_channels(guild_id, Some((channel, &clean)))
            .await
    }

    async fn subscribe_channels(
        &mut self,
        guild_id: &str,
        channel: Option<(&str, &[[usize; 2]])>,
    ) -> Result<()> {
        let mut subscription = json!({
            "typing": true,
            "activities": true,
            "threads": true,
        });
        if let Some((channel, ranges)) = channel {
            subscription["channels"] = json!({channel: ranges});
        }
        self.send(
            GUILD_SUBSCRIPTIONS_BULK,
            json!({"subscriptions": {guild_id: subscription}}),
        )
        .await
    }

    /// Starts sharing to the voice channel this account is in, or with no
    /// server, the DM call. Discord answers with STREAM_CREATE and then
    /// STREAM_SERVER_UPDATE.
    pub async fn create_stream(&mut self, guild_id: Option<&str>, channel_id: &str) -> Result<()> {
        self.send(
            STREAM_CREATE,
            json!({
                "type": if guild_id.is_some() { "guild" } else { "call" },
                "guild_id": guild_id,
                "channel_id": channel_id,
                "preferred_region": null,
            }),
        )
        .await
    }

    /// Starts watching someone's stream, answered like [`Self::create_stream`].
    pub async fn watch_stream(&mut self, stream_key: &str) -> Result<()> {
        self.send(STREAM_WATCH, json!({"stream_key": stream_key}))
            .await
    }

    /// Ends this account's own stream, or stops watching someone else's.
    pub async fn delete_stream(&mut self, stream_key: &str) -> Result<()> {
        self.send(STREAM_DELETE, json!({"stream_key": stream_key}))
            .await
    }

    pub async fn pause_stream(&mut self, stream_key: &str, paused: bool) -> Result<()> {
        self.send(
            STREAM_SET_PAUSED,
            json!({"stream_key": stream_key, "paused": paused}),
        )
        .await
    }

    /// Asks for these servers' soundboard sounds, which Discord sends as one
    /// SOUNDBOARD_SOUNDS for each.
    pub async fn request_soundboard_sounds(&mut self, guild_ids: &[String]) -> Result<()> {
        self.send(REQUEST_SOUNDBOARD_SOUNDS, json!({"guild_ids": guild_ids}))
            .await
    }

    /// Asks Discord for ephemeral channel info (voice status and `voice_start_time`)
    /// for `guild_id`, answered by a `CHANNEL_INFO` dispatch.
    pub async fn request_channel_info(&mut self, guild_id: &str) -> Result<()> {
        tracing::debug!(
            target: "yapfast_discord",
            guild_id,
            "sending REQUEST_CHANNEL_INFO (op 43)"
        );
        self.send(
            REQUEST_CHANNEL_INFO,
            json!({
                "guild_id": guild_id,
                "fields": ["status", "voice_start_time"],
            }),
        )
        .await
    }

    /// Whether Discord asked Yapfast to wait before asking about `guild_id`'s
    /// members again; requests until then aren't sent.
    pub fn members_held(&mut self, guild_id: &str) -> bool {
        let now = Instant::now();
        self.members_held.retain(|_, until| *until > now);
        self.members_held.contains_key(guild_id)
    }

    /// Asks for these members' server profiles, which arrive as GUILD_MEMBERS_CHUNK.
    pub async fn request_members(
        &mut self,
        guild_id: &str,
        user_ids: &[String],
        nonce: Option<&str>,
    ) -> Result<()> {
        if self.members_held(guild_id) {
            return Ok(());
        }
        let mut request = json!({"guild_id": [guild_id], "user_ids": user_ids, "presences": false});
        if let Some(nonce) = nonce {
            request["nonce"] = nonce.into();
        }
        self.send(REQUEST_GUILD_MEMBERS, request).await
    }

    /// Asks for up to `limit` members whose names start with `query`; they arrive as a
    /// GUILD_MEMBERS_CHUNK carrying `nonce`.
    pub async fn search_members(
        &mut self,
        guild_id: &str,
        query: &str,
        limit: u64,
        nonce: &str,
    ) -> Result<()> {
        if self.members_held(guild_id) {
            return Ok(());
        }
        self.send(
            REQUEST_GUILD_MEMBERS,
            json!({
                "guild_id": [guild_id],
                "query": query,
                "limit": limit,
                "presences": false,
                "nonce": nonce,
            }),
        )
        .await
    }

    /// The next dispatched event; an error ends the session.
    pub async fn next(&mut self) -> Result<Dispatch> {
        let dispatch = match self.events.recv().await {
            Some(event) => event?,
            None => return Err(anyhow!("the Discord gateway connection stopped")),
        };
        if dispatch.event == Event::RateLimited {
            self.rate_limited(&dispatch.data);
        }
        Ok(dispatch)
    }

    /// Discord refused a command for being sent too often. Only member
    /// requests are limited this way, per server; Yapfast holds them back for
    /// as long as Discord asks.
    fn rate_limited(&mut self, data: &Value) {
        let opcode = data["opcode"].as_u64();
        let wait = data["retry_after"].as_f64().unwrap_or(0.0);
        tracing::warn!(
            ?opcode,
            wait,
            "Discord's gateway asked Yapfast to slow down"
        );
        if opcode != Some(REQUEST_GUILD_MEMBERS) {
            return;
        }
        let Some(guild) = data["meta"]["guild_id"].as_str() else {
            return;
        };
        let wait = crate::limits::sent_seconds(wait, Duration::from_secs(1), MEMBERS_HELD);
        self.members_held
            .insert(guild.to_owned(), Instant::now() + wait);
    }

    /// Closes the connection, which ends the session.
    pub async fn close(mut self) {
        if self.commands.send(Command::Close).is_ok() {
            let _ = timeout(IO_TIMEOUT, &mut self.task).await;
        }
    }
}

/// Keeps commands under Discord's limit on what a connection sends.
struct Limiter {
    limit: usize,
    window: Duration,
    /// When the commands of the last window went.
    sent: VecDeque<Instant>,
}

impl Limiter {
    fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            sent: VecDeque::new(),
        }
    }

    /// When the next command may go.
    fn free_at(&mut self, now: Instant) -> Instant {
        while self
            .sent
            .front()
            .is_some_and(|sent| now.duration_since(*sent) >= self.window)
        {
            self.sent.pop_front();
        }
        match self.sent.front() {
            Some(oldest) if self.sent.len() >= self.limit => *oldest + self.window,
            _ => now,
        }
    }

    /// Whether the current sliding window is full right now without mutating `sent`.
    fn is_limited(&self, now: Instant) -> bool {
        self.used(now) >= self.limit
    }

    /// Number of commands sent within the active sliding window.
    fn used(&self, now: Instant) -> usize {
        self.sent
            .iter()
            .filter(|sent| now.duration_since(**sent) < self.window)
            .count()
    }

    /// Oldest timestamp still active inside the sliding window.
    fn oldest_active(&self, now: Instant) -> Option<Instant> {
        self.sent
            .iter()
            .copied()
            .find(|sent| now.duration_since(*sent) < self.window)
    }
}

/// Upper bound to wait for an in-flight RPC cover lookup so track text and its
/// resolved `mp:external/...` cover ship together in one `OP 3` update.
const ARTWORK_COALESCE: Duration = Duration::from_millis(450);

pub(crate) fn soundcloud_track(presence: &Value) -> Option<&Value> {
    presence["activities"]
        .as_array()?
        .iter()
        .find(|activity| activity["type"] == 2 && activity["name"] == "SoundCloud")
}

pub(crate) fn soundcloud_cover(track: &Value) -> bool {
    track["assets"]["large_image"]
        .as_str()
        .is_some_and(|image| !image.is_empty())
}

fn primary_activity_identity(presence: &Value) -> Option<(u64, &str, Option<&str>, Option<&str>)> {
    presence["activities"]
        .as_array()?
        .iter()
        .find(|activity| activity["type"] != 4)
        .and_then(|activity| {
            Some((
                activity["type"].as_u64()?,
                activity["name"].as_str()?,
                activity["application_id"].as_str(),
                activity["details"].as_str(),
            ))
        })
}

fn same_pending_activity(old: &Value, new: &Value) -> bool {
    primary_activity_identity(old) == primary_activity_identity(new)
}

fn primary_activity_has_cover(presence: &Value) -> bool {
    presence["activities"]
        .as_array()
        .and_then(|list| list.iter().find(|activity| activity["type"] != 4))
        .is_some_and(|activity| {
            activity["assets"]["large_image"]
                .as_str()
                .is_some_and(|image| !image.is_empty())
        })
}

fn has_non_custom_activity(presence: &Value) -> bool {
    presence["activities"]
        .as_array()
        .is_some_and(|list| list.iter().any(|activity| activity["type"] != 4))
}

/// Selects the effective visible presence for this account from Discord's
/// `READY.sessions` / `SESSIONS_REPLACE` session list, accounting for multi-device
/// sessions (`"all"` summary or desktop/web/mobile fallback).
fn confirmed_presence_from_sessions(
    sessions: &[Value],
    own_session_id: Option<&str>,
) -> Option<Value> {
    if sessions.is_empty() {
        return None;
    }
    let own = own_session_id.and_then(|id| {
        sessions
            .iter()
            .find(|session| session["session_id"].as_str() == Some(id))
    });
    let all = sessions
        .iter()
        .find(|session| session["session_id"].as_str() == Some("all"));
    let status = all
        .or(own)
        .or_else(|| sessions.first())
        .and_then(|session| session["status"].as_str())
        .unwrap_or("online");

    let mut client_status = serde_json::Map::new();
    for session in sessions {
        if session["session_id"].as_str() == Some("all") {
            continue;
        }
        let Some(client) = session["client_info"]["client"].as_str() else {
            continue;
        };
        let Some(s) = session["status"].as_str() else {
            continue;
        };
        if matches!(client, "desktop" | "web" | "mobile") && !matches!(s, "offline" | "invisible") {
            client_status.insert(client.to_owned(), Value::String(s.to_owned()));
        }
    }

    let has_activity = |session: &Value| {
        session["activities"].as_array().is_some_and(|list| {
            list.iter()
                .any(|item| crate::activity::activity(item).is_some())
        })
    };
    let client_rank = |session: &Value| match session["client_info"]["client"].as_str() {
        Some("desktop") => 0_u8,
        Some("web") => 1,
        Some("mobile") => 2,
        _ => 3,
    };
    let chosen = if own.is_some_and(has_activity) {
        own
    } else if all.is_some_and(has_activity) {
        all
    } else {
        sessions
            .iter()
            .filter(|session| {
                session["session_id"].as_str() != Some("all")
                    && session["status"].as_str() != Some("offline")
                    && has_activity(session)
            })
            .min_by_key(|session| client_rank(session))
            .or(own)
            .or(all)
            .or_else(|| sessions.first())
    };

    let mut activities = chosen
        .and_then(|session| session["activities"].as_array())
        .cloned()
        .unwrap_or_default();
    if !activities.iter().any(|item| item["type"] == 4)
        && let Some(custom) = all
            .into_iter()
            .chain(own)
            .chain(sessions.iter())
            .filter_map(|session| session["activities"].as_array())
            .flatten()
            .find(|item| item["type"] == 4)
    {
        activities.push(custom.clone());
    }

    Some(json!({
        "status": status,
        "client_status": Value::Object(client_status),
        "activities": Value::Array(activities),
    }))
}

/// Strips internal `_artwork_pending` markers before comparing or writing
/// Gateway JSON, returning whether any activity in `presence` carried one.
pub(crate) fn take_artwork_pending(presence: &mut Value) -> bool {
    let mut pending = presence
        .as_object_mut()
        .is_some_and(|map| map.remove("_artwork_pending") == Some(Value::Bool(true)));
    if let Some(activities) = presence["activities"].as_array_mut() {
        for activity in activities {
            if let Some(map) = activity.as_object_mut()
                && map.remove("_artwork_pending") == Some(Value::Bool(true))
            {
                pending = true;
            }
        }
    }
    pending
}

#[derive(PartialEq, Eq)]
struct ActivitySignature<'a> {
    kind: u64,
    name: &'a str,
    application_id: Option<&'a str>,
    details: Option<&'a str>,
    state: Option<&'a str>,
}

fn primary_activity_signature(presence: &Value) -> Option<ActivitySignature<'_>> {
    presence["activities"]
        .as_array()?
        .iter()
        .find(|activity| activity["type"] != 4)
        .and_then(|activity| {
            Some(ActivitySignature {
                kind: activity["type"].as_u64()?,
                name: activity["name"].as_str()?,
                application_id: activity["application_id"].as_str(),
                details: activity["details"].as_str(),
                state: activity["state"].as_str(),
            })
        })
}

/// Checks whether a server-confirmed session payload matches the latest presence
/// we wrote via OP 3, preventing an unrelated `SESSIONS_REPLACE` (e.g. from another
/// device or before Discord applied our update) from falsely confirming a newer track,
/// while still accepting valid confirmations where Discord normalized or dropped cover art.
pub(crate) fn presence_matches_expected(confirmed: Option<&Value>, expected: &Value) -> bool {
    let expected_sig = primary_activity_signature(expected);
    let confirmed_sig = confirmed.and_then(primary_activity_signature);
    expected_sig == confirmed_sig
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresenceTiming {
    pub queued: Option<std::time::Instant>,
    pub eligible: Option<std::time::Instant>,
    pub written: Option<std::time::Instant>,
    pub confirmed: Option<std::time::Instant>,
    pub activity: Option<Arc<crate::activity::Activity>>,
}

/// The activity confirmed (or written on fallback peers) for this session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresencePreview {
    /// Local transport observations. Never serialized into a presence.
    pub timing: PresenceTiming,
    pub sent: Option<Arc<crate::activity::Activity>>,
    pub sent_presence: Option<Arc<Value>>,
    pub pending: bool,
    /// True when `sent` / `sent_presence` reflects Discord's `READY.sessions` / `SESSIONS_REPLACE`.
    pub server_confirmed: bool,
    /// True only when `server_confirmed` AND the confirmed session matches our latest written OP 3.
    pub confirmed_matches_latest: bool,
    /// True only when an update is genuinely queued behind Discord's 5/20s limit.
    pub rate_limited: bool,
}

fn preview_activity(presence: &Value) -> Option<crate::activity::Activity> {
    presence["activities"]
        .as_array()?
        .iter()
        .find_map(crate::activity::activity)
}

struct PendingPresence {
    queued_at: Instant,
    due: Instant,
    reason: &'static str,
    data: Value,
}

/// One connection to the gateway, and the session it carries on.
struct Connection {
    preview: watch::Sender<PresencePreview>,
    external_pending: bool,
    socket: Socket,
    inflater: Inflater,
    sequence: Option<u64>,
    interval: Duration,
    next_heartbeat: Instant,
    /// Discord acknowledged the last heartbeat; a connection that stops
    /// answering is dead, and resumes.
    acked: bool,
    token: std::sync::Arc<std::sync::RwLock<String>>,
    /// The session, and where it resumes, from READY.
    session_id: Option<String>,
    resume_url: Option<String>,
    limiter: Limiter,
    /// Presence updates, which Discord allows 5 of in 20 seconds; the
    /// latest waits, replacing any before it, while that's used up.
    presences: Limiter,
    presence: Option<PendingPresence>,
    last_presence: Option<Value>,
    /// Server-confirmed presence from `READY.sessions` / `SESSIONS_REPLACE`.
    confirmed_presence: Option<Value>,
    server_confirmed: bool,
    awaiting_confirm: bool,
    last_op3_written: Option<Instant>,
    timing: PresenceTiming,
    /// Resumes tried since Discord last confirmed one.
    resumes: u32,
}

impl Connection {
    fn visible_presence(&self) -> Option<&Value> {
        if self.server_confirmed {
            self.confirmed_presence.as_ref()
        } else {
            self.last_presence.as_ref()
        }
    }

    fn preview_pending(&self, next: &Value) {
        let candidate = preview_activity(next);
        let external = self.external_pending;
        let awaiting = self.awaiting_confirm;
        let rate_limited = self.presences.is_limited(Instant::now());
        self.preview.send_if_modified(|preview| {
            let pending = external || awaiting || preview.sent.as_deref() != candidate.as_ref();
            let confirmed_matches = self.timing.confirmed.is_some() && !pending && !awaiting;
            let changed_pending = std::mem::replace(&mut preview.pending, pending) != pending;
            let changed_limited =
                std::mem::replace(&mut preview.rate_limited, rate_limited) != rate_limited;
            let changed_match =
                std::mem::replace(&mut preview.confirmed_matches_latest, confirmed_matches)
                    != confirmed_matches;
            changed_pending || changed_limited || changed_match
        });
    }

    fn preview_sent(&self) {
        let visible = self.visible_presence();
        let sent = visible.and_then(preview_activity);
        let sent_presence = visible.cloned().map(Arc::new);
        let pending = self.external_pending
            || self.awaiting_confirm
            || self
                .presence
                .as_ref()
                .is_some_and(|next| preview_activity(&next.data) != sent);
        let rate_limited = self.presence.is_some() && self.presences.is_limited(Instant::now());
        let server_confirmed = self.server_confirmed;
        let confirmed_matches_latest = server_confirmed
            && !self.awaiting_confirm
            && !pending
            && self.timing.confirmed.is_some()
            && self.last_presence.as_ref().is_some_and(|expected| {
                presence_matches_expected(self.confirmed_presence.as_ref(), expected)
            });
        self.preview.send_if_modified(|preview| {
            if preview.timing == self.timing
                && preview.sent.as_deref() == sent.as_ref()
                && preview.sent_presence == sent_presence
                && preview.pending == pending
                && preview.server_confirmed == server_confirmed
                && preview.confirmed_matches_latest == confirmed_matches_latest
                && preview.rate_limited == rate_limited
            {
                return false;
            }
            *preview = PresencePreview {
                timing: self.timing.clone(),
                sent: sent.map(Arc::new),
                sent_presence,
                pending,
                server_confirmed,
                confirmed_matches_latest,
                rate_limited,
            };
            true
        });
    }

    /// Carries the session until the gateway closes it or it ends; then
    /// passes on why.
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        events: mpsc::UnboundedSender<Result<Dispatch>>,
    ) {
        // A command waiting for the send limit, or for the connection to
        // resume.
        let mut held = None;
        loop {
            let lost = match self.serve(&mut commands, &events, &mut held).await {
                Ok(()) => return,
                Err(error) => error,
            };
            let pending = self.external_pending
                || self.presence.is_some()
                || self.preview.borrow().sent.is_some();
            self.timing = PresenceTiming::default();
            self.preview.send_replace(PresencePreview {
                timing: PresenceTiming::default(),
                sent: None,
                sent_presence: None,
                pending,
                server_confirmed: self.server_confirmed,
                confirmed_matches_latest: false,
                rate_limited: false,
            });
            if let Err(error) = self.resume(lost).await {
                let _ = events.send(Err(error));
                return;
            }
        }
    }

    /// Sends commands and heartbeats and passes on events until the gateway
    /// closes the connection, or it's lost.
    async fn serve(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<Command>,
        events: &mpsc::UnboundedSender<Result<Dispatch>>,
        held: &mut Option<(u64, Value)>,
    ) -> Result<()> {
        loop {
            let now = Instant::now();
            let free_at = self.limiter.free_at(now);
            let earliest_legal = self.presences.free_at(now).max(free_at);
            let presence_at =
                earliest_legal.max(self.presence.as_ref().map_or(now, |pending| pending.due));
            let due_reason = if self.presences.free_at(now) > now {
                "rate_limit"
            } else if free_at > now {
                "gateway_limit"
            } else {
                self.presence
                    .as_ref()
                    .map_or("immediate", |pending| pending.reason)
            };
            tokio::select! {
                () = tokio::time::sleep_until(self.next_heartbeat) => {
                    if !self.acked {
                        bail!("Discord's gateway stopped answering heartbeats");
                    }
                    self.write(HEARTBEAT, &json!(self.sequence)).await?;
                    self.acked = false;
                    self.next_heartbeat = Instant::now() + self.interval;
                }
                () = tokio::time::sleep_until(free_at), if held.is_some() => {
                    if let Some((op, data)) = held.as_ref() {
                        self.write(*op, data).await?;
                    }
                    *held = None;
                }
                () = tokio::time::sleep_until(presence_at), if self.presence.is_some() && self.resumes == 0 => {
                    if let Some(pending) = self.presence.take() {
                        let started = Instant::now();
                        if let Err(error) = self.write(PRESENCE_UPDATE, &pending.data).await {
                            self.presence = Some(pending);
                            self.preview_sent();
                            return Err(error);
                        }
                        let written_at = Instant::now();
                        self.presences.sent.push_back(written_at);
                        let slots_used = self.presences.used(written_at);
                        self.last_op3_written = Some(written_at);
                        self.timing=PresenceTiming{
                            queued:Some(pending.queued_at.into_std()),eligible:Some(presence_at.into_std()),
                            written:Some(written_at.into_std()),confirmed:None,
                            activity:preview_activity(&pending.data).map(Arc::new),
                        };
                        if self.server_confirmed {
                            self.awaiting_confirm = true;
                        }
                        let soundcloud = soundcloud_track(&pending.data);
                        tracing::debug!(target: "yapfast_media",
                            due_reason,
                            queued_ms = written_at.saturating_duration_since(pending.queued_at).as_millis() as u64,
                            overdue_ms = written_at.saturating_duration_since(pending.due).as_millis() as u64,
                            slots_used,
                            slots_limit = PRESENCE_LIMIT,
                            corr_id = soundcloud.and_then(|track| track["details"].as_str()).map(crate::own_activity::trace_track),
                            write_ms = started.elapsed().as_millis() as u64,
                            paused = soundcloud.is_some_and(|track| crate::own_activity::is_paused_state(track["state"].as_str())),
                            has_cover = soundcloud.is_some_and(soundcloud_cover),
                            "op3_written");
                        self.last_presence = Some(pending.data);
                        self.preview_sent();
                    }
                }
                command = commands.recv(), if held.is_none() => match command {
                    Some(Command::MarkPending(pending)) => {
                        self.external_pending = pending;
                        if let Some(next) = &self.presence {
                            self.preview_pending(&next.data);
                        } else {
                            self.preview_sent();
                        }
                    }
                    Some(Command::Send(PRESENCE_UPDATE, mut data)) => {
                        let artwork_pending = take_artwork_pending(&mut data);
                        self.external_pending = artwork_pending;
                        if self
                            .last_presence
                            .as_ref()
                            .is_some_and(|last| crate::own_activity::same_effective_presence(last, &data))
                        {
                            self.presence = None;
                            self.preview_sent();
                            continue;
                        }
                        let same_pending = self
                            .presence
                            .as_ref()
                            .is_some_and(|pending| same_pending_activity(&pending.data, &data));
                        let queued_at = if same_pending {
                            self.presence.as_ref().map_or(now, |pending| pending.queued_at)
                        } else {
                            now
                        };
                        let status_changed = self.last_presence.as_ref().is_some_and(|prev| {
                            prev["status"] != data["status"]
                                || prev["afk"] != data["afk"]
                                || prev["since"] != data["since"]
                        });
                        let activity_churn = !status_changed
                            && (has_non_custom_activity(&data)
                                || self
                                    .last_presence
                                    .as_ref()
                                    .is_some_and(has_non_custom_activity));
                        let cover_attach = !artwork_pending
                            && primary_activity_has_cover(&data)
                            && self.last_presence.as_ref().is_some_and(|last| {
                                same_pending_activity(last, &data)
                                    && !primary_activity_has_cover(last)
                            });
                        let used = self.presences.used(now);
                        let burst = if activity_churn
                            && !cover_attach
                            && self.presences.window >= Duration::from_secs(1)
                        {
                            match used {
                                0..=1 => Duration::ZERO,
                                2 => Duration::from_millis(150),
                                3 => Duration::from_millis(250),
                                _ => Duration::from_millis(350),
                            }
                        } else {
                            Duration::ZERO
                        };
                        let mut burst_due = queued_at + burst;
                        if used >= PRESENCE_LIMIT - 1
                            && let Some(oldest) = self.presences.oldest_active(now)
                        {
                            burst_due = burst_due.min(oldest + self.presences.window);
                        }
                        let artwork_due = if artwork_pending {
                            queued_at + ARTWORK_COALESCE
                        } else {
                            now
                        };
                        let due = burst_due.max(artwork_due).max(now);
                        let scheduled_due_ms = earliest_legal
                            .max(due)
                            .saturating_duration_since(now)
                            .as_millis() as u64;
                        let enqueue_reason = if self.presences.free_at(now) > now {
                            "rate_limit"
                        } else if free_at > now {
                            "gateway_limit"
                        } else if artwork_pending && artwork_due >= burst_due {
                            "coalesce_artwork"
                        } else if burst_due > now {
                            "burst_debounce"
                        } else {
                            "immediate"
                        };
                        tracing::debug!(target: "yapfast_media",
                            earliest_legal_ms = earliest_legal.saturating_duration_since(now).as_millis() as u64,
                            due_ms = scheduled_due_ms,
                            due_reason = enqueue_reason,
                            slots_used = used,
                            replaces_pending = self.presence.is_some(),
                            same_pending,
                            artwork_pending,
                            has_cover = soundcloud_track(&data).is_some_and(soundcloud_cover),
                            paused = soundcloud_track(&data).is_some_and(|track| crate::own_activity::is_paused_state(track["state"].as_str())),
                            corr_id = soundcloud_track(&data).and_then(|track| track["details"].as_str()).map(crate::own_activity::trace_track),
                            "presence_enqueued");
                        self.preview_pending(&data);
                        self.presence = Some(PendingPresence {
                            queued_at,
                            due,
                            reason: enqueue_reason,
                            data,
                        });
                    }
                    Some(Command::Send(op, data)) => {
                        if free_at > Instant::now() {
                            tracing::warn!("holding back a gateway command to stay under Discord's limit");
                        }
                        *held = Some((op, data));
                    }
                    Some(Command::Close) | None => {
                        let _ = timeout(IO_TIMEOUT, self.socket.close(None)).await;
                        return Ok(());
                    }
                },
                message = self.receive() => {
                    if let Some(dispatch) = self.handle(message?).await? {
                        let _ = events.send(Ok(dispatch));
                    }
                }
            }
        }
    }

    /// Acts on a message from the gateway, returning it if it's an event.
    async fn handle(&mut self, mut message: Value) -> Result<Option<Dispatch>> {
        if let Some(sequence) = message["s"].as_u64() {
            if self.sequence.is_some_and(|last| sequence <= last)
                && message["t"] == "SESSIONS_REPLACE"
            {
                return Ok(None);
            }
            self.sequence = Some(sequence);
        }
        match message["op"].as_u64() {
            Some(DISPATCH) => {
                let event = Event::parse(message["t"].as_str().unwrap_or_default());
                let data = message.get_mut("d").map(Value::take).unwrap_or(Value::Null);
                match event {
                    Event::Ready => {
                        if let Some(token) = crate::ready::auth_token(&data) {
                            set_token(&self.token, token);
                        }
                        self.timing = PresenceTiming::default();
                        self.awaiting_confirm = false;
                        self.confirmed_presence = None;
                        self.server_confirmed = false;
                        self.session_id = data["session_id"].as_str().map(str::to_owned);
                        self.resume_url = data["resume_gateway_url"]
                            .as_str()
                            .filter(|url| secure(url))
                            .map(str::to_owned);
                        if let Some(sessions) = data["sessions"].as_array()
                            && let Some(confirmed) = confirmed_presence_from_sessions(
                                sessions,
                                self.session_id.as_deref(),
                            )
                        {
                            self.server_confirmed = true;
                            self.awaiting_confirm = false;
                            self.confirmed_presence = Some(confirmed);
                        }
                        self.preview_sent();
                    }
                    Event::SessionsReplace => {
                        if let Some(sessions) = data.as_array() {
                            self.server_confirmed = true;
                            self.confirmed_presence = confirmed_presence_from_sessions(
                                sessions,
                                self.session_id.as_deref(),
                            );
                            // The aggregate remains useful for display, but is not an ack.
                            let own = self
                                .session_id
                                .as_deref()
                                .filter(|id| !id.is_empty() && *id != "all")
                                .and_then(|id| {
                                    let mut matching = sessions
                                        .iter()
                                        .filter(|s| s["session_id"].as_str() == Some(id));
                                    let first = matching.next()?;
                                    (matching.next().is_none() && first["status"] != "offline")
                                        .then_some(first)
                                });
                            let matched_expected = self.timing.written.is_some()
                                && own.is_some_and(|session| {
                                    self.last_presence.as_ref().is_some_and(|expected| {
                                        presence_matches_expected(Some(session), expected)
                                    })
                                });
                            if matched_expected {
                                self.awaiting_confirm = false;
                                self.timing
                                    .confirmed
                                    .get_or_insert_with(std::time::Instant::now);
                            } else {
                                self.timing.confirmed = None;
                            }
                            let since_op3_ms = self
                                .last_op3_written
                                .map(|at| at.elapsed().as_millis() as u64);
                            let confirmed = self.confirmed_presence.as_ref();
                            let soundcloud = confirmed.and_then(soundcloud_track);
                            let activities_count = confirmed
                                .and_then(|presence| presence["activities"].as_array())
                                .map_or(0, Vec::len);
                            tracing::debug!(
                                target: "yapfast_media",
                                ?since_op3_ms,
                                matched_expected,
                                corr_id = soundcloud
                                    .and_then(|track| track["details"].as_str())
                                    .map(crate::own_activity::trace_track),
                                paused = soundcloud.is_some_and(|track| {
                                    crate::own_activity::is_paused_state(track["state"].as_str())
                                }),
                                has_cover = soundcloud.is_some_and(soundcloud_cover),
                                activities_count,
                                "sessions_replace_confirmed"
                            );
                            self.preview_sent();
                        }
                    }
                    Event::Resumed => {
                        if let Some(pending) = &mut self.presence {
                            // Give the updates accumulated during the interruption a turn.
                            pending.due =
                                pending.due.max(Instant::now() + Duration::from_millis(150));
                        }
                        self.preview_sent();
                        tracing::info!("resumed the Discord gateway session");
                        self.resumes = 0;
                    }
                    _ => {}
                }
                return Ok(Some(Dispatch { event, data }));
            }
            Some(HEARTBEAT) => self.write(HEARTBEAT, &json!(self.sequence)).await?,
            Some(HEARTBEAT_ACK) => self.acked = true,
            Some(RECONNECT) => bail!("Discord asked the gateway to reconnect"),
            // `d` says whether the session may resume.
            Some(INVALID_SESSION) if message["d"] == true => {
                bail!("Discord asked the gateway to resume")
            }
            Some(INVALID_SESSION) => {
                self.session_id = None;
                return Err(Invalidated.into());
            }
            _ => {}
        }
        Ok(None)
    }

    /// Sends a command on this connection, counting it against the send
    /// limit unless it's a heartbeat.
    async fn write(&mut self, op: u64, data: &Value) -> Result<()> {
        if op != HEARTBEAT {
            self.limiter.sent.push_back(Instant::now());
        }
        let payload = json!({"op": op, "d": data}).to_string();
        timeout(IO_TIMEOUT, self.socket.send(Message::text(payload)))
            .await
            .context("Discord's gateway stopped taking commands")?
            .context("could not send to Discord's gateway")
    }

    /// Reads HELLO and sets the heartbeat from it.
    async fn greeted(&mut self) -> Result<()> {
        let hello = timeout(IO_TIMEOUT, self.receive())
            .await
            .context("Discord's gateway didn't greet")??;
        if hello["op"] != HELLO {
            bail!("Discord's gateway didn't greet as expected");
        }
        let interval = hello["d"]["heartbeat_interval"]
            .as_u64()
            .context("Discord's gateway sent no heartbeat interval")?;
        self.interval = crate::limits::sent_seconds(
            interval as f64 / 1000.0,
            Duration::from_millis(100),
            Duration::from_secs(300),
        );
        // Discord asks for the first heartbeat after a random part of the interval.
        self.next_heartbeat = Instant::now() + self.interval.mul_f64(rand::random::<f64>());
        self.acked = true;
        Ok(())
    }

    /// Connects again and resumes the session after the connection was
    /// `lost`; Discord then replays what was missed, ending with RESUMED.
    /// Passes on `lost` when the session can't resume.
    async fn resume(&mut self, lost: anyhow::Error) -> Result<()> {
        let resumable = lost.downcast_ref::<Invalidated>().is_none()
            && !lost
                .downcast_ref::<Closed>()
                .is_some_and(Closed::ends_session);
        let (Some(session_id), Some(resume_url), true) =
            (self.session_id.clone(), self.resume_url.clone(), resumable)
        else {
            return Err(lost);
        };
        tracing::info!(error = %lost, "resuming the Discord gateway session");
        let url = format!("{}{QUERY}", resume_url.trim_end_matches('/'));
        loop {
            if self.resumes >= RESUME_TRIES {
                return Err(lost.context("could not resume the gateway session"));
            }
            // A resume that didn't hold waits longer before the next.
            if self.resumes > 0 {
                let wait = RESUME_WAIT * 2u32.pow(self.resumes)
                    + rand::random_range(Duration::ZERO..RESUME_WAIT);
                tokio::time::sleep(wait).await;
            }
            self.resumes += 1;
            match self.reconnect(&url, &session_id).await {
                Ok(()) => return Ok(()),
                Err(error) => tracing::warn!(%error, "could not resume the gateway session"),
            }
        }
    }

    async fn reconnect(&mut self, url: &str, session_id: &str) -> Result<()> {
        // Dropping the old connection without a close frame keeps the
        // session; a normal close would end it.
        self.socket = open(url).await?;
        self.inflater = Inflater::default();
        self.limiter.sent.clear();
        self.greeted().await?;
        let resume = json!({
            "token": self.token.read().unwrap_or_else(std::sync::PoisonError::into_inner).as_str(),
            "session_id": session_id,
            "seq": self.sequence,
        });
        self.write(RESUME, &resume).await
    }

    async fn receive(&mut self) -> Result<Value> {
        loop {
            let message = self
                .socket
                .next()
                .await
                .ok_or_else(|| anyhow!("Discord closed the gateway"))?
                .context("lost the connection to Discord's gateway")?;
            match message {
                Message::Text(text) => {
                    return serde_json::from_str(&text)
                        .context("could not understand Discord's gateway");
                }
                Message::Binary(data) => {
                    if let Some(payload) = self.inflater.push(&data)? {
                        return Ok(payload);
                    }
                }
                Message::Close(frame) => {
                    let (code, reason) = frame
                        .map(|frame| (frame.code, frame.reason.to_string()))
                        .unwrap_or((CloseCode::Status, String::new()));
                    return Err(Closed {
                        code: u16::from(code),
                        reason,
                    }
                    .into());
                }
                _ => {}
            }
        }
    }
}

fn set_token(credential: &std::sync::RwLock<String>, token: &str) {
    let mut current = credential
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if current.as_str() != token {
        *current = token.to_owned();
    }
}

/// The gateway's zlib-stream compression: one zlib stream through the whole
/// connection, each payload ending with a sync flush, so a payload may come
/// in more than one message.
struct Inflater {
    zlib: flate2::Decompress,
    /// A payload's start, until its last message comes.
    partial: Vec<u8>,
    inflated: Vec<u8>,
}

/// The end of each payload: zlib's sync flush marker.
const FLUSHED: [u8; 4] = [0x00, 0x00, 0xff, 0xff];
/// The most one payload may inflate to. READY is the largest, a few MiB on
/// an account in many servers.
const MAX_PAYLOAD: usize = 256 << 20;
/// Buffers larger than this go after the payload that needed them, rather
/// than staying for the connection's life.
const KEPT_BUFFER: usize = 256 << 10;

impl Default for Inflater {
    fn default() -> Self {
        Self {
            zlib: flate2::Decompress::new(true),
            partial: Vec::new(),
            inflated: Vec::new(),
        }
    }
}

impl Inflater {
    /// Takes the next message, returning the payload it completes.
    fn push(&mut self, data: &[u8]) -> Result<Option<Value>> {
        let compressed = if self.partial.is_empty() && data.ends_with(&FLUSHED) {
            data
        } else {
            if self.partial.len() + data.len() > MAX_PAYLOAD {
                bail!("Discord's gateway sent too much at once");
            }
            self.partial.extend_from_slice(data);
            if !self.partial.ends_with(&FLUSHED) {
                return Ok(None);
            }
            &self.partial
        };
        let inflated = inflate(&mut self.zlib, compressed, &mut self.inflated);
        let payload = inflated.and_then(|()| {
            serde_json::from_slice(&self.inflated).context("could not understand Discord's gateway")
        });
        self.partial.clear();
        self.inflated.clear();
        for buffer in [&mut self.partial, &mut self.inflated] {
            if buffer.capacity() > KEPT_BUFFER {
                *buffer = Vec::new();
            }
        }
        payload.map(Some)
    }
}

/// Inflates all of `compressed` into `out`.
fn inflate(zlib: &mut flate2::Decompress, compressed: &[u8], out: &mut Vec<u8>) -> Result<()> {
    inflate_capped(zlib, compressed, out, MAX_PAYLOAD)
}

fn inflate_capped(
    zlib: &mut flate2::Decompress,
    mut compressed: &[u8],
    out: &mut Vec<u8>,
    max_payload: usize,
) -> Result<()> {
    loop {
        if out.len() == out.capacity() {
            if out.len() >= max_payload {
                bail!("Discord's gateway sent too much at once");
            }
            let remaining = max_payload - out.len();
            let extra = compressed
                .len()
                .saturating_mul(6)
                .max(32 << 10)
                .min(remaining);
            out.reserve_exact(extra);
        }
        let (read, written) = (zlib.total_in(), out.len());
        zlib.decompress_vec(compressed, out, flate2::FlushDecompress::Sync)
            .context("could not inflate what Discord's gateway sent")?;
        if out.len() > max_payload {
            bail!("Discord's gateway sent too much at once");
        }
        let used = (zlib.total_in() - read) as usize;
        compressed = &compressed[used..];
        let room = out.len() < out.capacity();
        // Done once the input is used up and zlib had room to spare.
        if compressed.is_empty() && room {
            return Ok(());
        }
        if used == 0 && out.len() == written && room {
            bail!("Discord's gateway sent a compressed stream that stopped");
        }
    }
}

/// Whether a gateway address keeps the token it's sent private: TLS, or a
/// test server on this machine.
fn secure(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    match url.scheme() {
        "wss" => true,
        "ws" => match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(domain)) => domain == "localhost",
            None => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;

    /// Discord's gateway, played in the test.
    struct Discord {
        listener: TcpListener,
        url: String,
    }

    impl Discord {
        async fn new() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            Self { listener, url }
        }

        /// Takes the next connection, greeting it with a heartbeat interval.
        async fn accept(&self, interval: Duration) -> Peer {
            let (stream, _) = self.listener.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut peer = Peer {
                socket,
                sequence: 0,
                heartbeats: 0,
            };
            let interval = u64::try_from(interval.as_millis()).unwrap();
            peer.send(json!({"op": HELLO, "d": {"heartbeat_interval": interval}}))
                .await;
            peer
        }

        /// A session that's READY, with the connection Discord holds.
        async fn session(&self, interval: Duration, limiter: Limiter) -> (Gateway, Peer) {
            let mut reconnects = Reconnects::default();
            let (connected, peer) = tokio::join!(
                Gateway::connect_to(&self.url, "token", json!({}), &mut reconnects, limiter),
                async {
                    let mut peer = self.accept(interval).await;
                    assert_eq!(peer.command().await["op"], IDENTIFY);
                    let ready = json!({"session_id": "session", "resume_gateway_url": self.url});
                    peer.dispatch("READY", ready).await;
                    peer
                },
            );
            let (gateway, ready) = connected.unwrap();
            assert_eq!(ready["session_id"], "session");
            (gateway, peer)
        }
    }

    #[tokio::test]
    async fn dispatch_moves_the_payload_without_copying_it() {
        let discord = Discord::new().await;
        let (socket, _peer) = tokio::join!(open(&discord.url), discord.accept(SLOW_HEARTBEAT));
        let mut connection = Connection {
            preview: watch::channel(PresencePreview::default()).0,
            external_pending: false,
            socket: socket.unwrap(),
            inflater: Inflater::default(),
            sequence: None,
            interval: SLOW_HEARTBEAT,
            next_heartbeat: Instant::now(),
            acked: true,
            token: std::sync::Arc::new(std::sync::RwLock::new("token".into())),
            session_id: None,
            resume_url: None,
            limiter: limiter(),
            presences: Limiter::new(PRESENCE_LIMIT, presence_window()),
            presence: None,
            last_presence: None,
            confirmed_presence: None,
            server_confirmed: false,
            awaiting_confirm: false,
            last_op3_written: None,
            timing: PresenceTiming::default(),
            resumes: 0,
        };
        let message = json!({
            "op": DISPATCH,
            "s": 2,
            "t": "READY_SUPPLEMENTAL",
            "d": { "large": "x".repeat(1024 * 1024) },
        });
        let address = message["d"]["large"].as_str().unwrap().as_ptr();
        let dispatch = connection.handle(message).await.unwrap().unwrap();
        assert_eq!(dispatch.data["large"].as_str().unwrap().as_ptr(), address);
        assert_eq!(connection.sequence, Some(2));
    }

    /// One connection, from Discord's side.
    struct Peer {
        socket: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        sequence: u64,
        /// Heartbeats received and acknowledged.
        heartbeats: usize,
    }

    impl Peer {
        async fn send(&mut self, message: Value) {
            self.socket
                .send(Message::text(message.to_string()))
                .await
                .unwrap();
        }

        async fn dispatch(&mut self, name: &str, data: Value) {
            self.sequence += 1;
            let message = json!({"op": DISPATCH, "s": self.sequence, "t": name, "d": data});
            self.send(message).await;
        }

        async fn close(&mut self, code: u16) {
            let frame = CloseFrame {
                code: CloseCode::from(code),
                reason: "test".into(),
            };
            self.socket.close(Some(frame)).await.unwrap();
        }

        /// The next command other than a heartbeat; heartbeats are
        /// acknowledged and counted.
        async fn command(&mut self) -> Value {
            loop {
                let message = timeout(Duration::from_secs(5), self.socket.next())
                    .await
                    .expect("Yapfast sent nothing")
                    .expect("Yapfast closed the connection")
                    .unwrap();
                let Message::Text(text) = message else {
                    continue;
                };
                let command: Value = serde_json::from_str(&text).unwrap();
                if command["op"] != HEARTBEAT {
                    return command;
                }
                self.heartbeats += 1;
                self.send(json!({"op": HEARTBEAT_ACK})).await;
            }
        }
    }

    const SLOW_HEARTBEAT: Duration = Duration::from_secs(40);

    fn limiter() -> Limiter {
        Limiter::new(SEND_LIMIT, SEND_WINDOW)
    }

    async fn next(gateway: &mut Gateway) -> Result<Dispatch> {
        timeout(Duration::from_secs(5), gateway.next())
            .await
            .expect("no event came")
    }

    #[tokio::test]
    async fn resumes_a_lost_connection_where_it_left_off() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        peer.dispatch("MESSAGE_CREATE", json!({"id": "1"})).await;
        assert_eq!(
            next(&mut gateway).await.unwrap().event,
            Event::MessageCreate
        );

        let mut preview = gateway.presence_preview();
        gateway
            .update_presence(json!({"activities": [
                {"name": "SoundCloud", "type": 2, "details": "Track"}
            ]}))
            .await
            .unwrap();
        assert_eq!(peer.command().await["op"], PRESENCE_UPDATE);
        let sent = preview
            .wait_for(|state| state.sent.is_some())
            .await
            .unwrap()
            .sent
            .clone();

        // The connection drops without a close frame.
        drop(peer);
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        let resume = peer.command().await;
        assert!(preview.borrow().sent.is_none() && preview.borrow().pending);
        assert_eq!(resume["op"], RESUME);
        assert_eq!(resume["d"]["session_id"], "session");
        assert_eq!(resume["d"]["seq"], 2, "READY, then the message");
        peer.sequence = 2;
        peer.dispatch("MESSAGE_CREATE", json!({"id": "2"})).await;
        peer.dispatch("RESUMED", json!({})).await;
        let missed = next(&mut gateway).await.unwrap();
        assert_eq!(missed.data["id"], "2");
        assert_eq!(next(&mut gateway).await.unwrap().event, Event::Resumed);

        assert_eq!(preview.borrow().sent, sent);
        assert!(!preview.borrow().pending);

        // Commands go on the new connection.
        gateway.subscribe("guild", None).await.unwrap();
        assert_eq!(peer.command().await["op"], GUILD_SUBSCRIPTIONS_BULK);

        gateway.request_channel_info("guild").await.unwrap();
        let info_req = peer.command().await;
        assert_eq!(info_req["op"], REQUEST_CHANNEL_INFO);
        assert_eq!(info_req["d"]["guild_id"], "guild");
        assert_eq!(
            info_req["d"]["fields"],
            json!(["status", "voice_start_time"])
        );

        // Discord's RECONNECT resumes too.
        peer.send(json!({"op": RECONNECT})).await;
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        assert_eq!(peer.command().await["op"], RESUME);
    }

    #[tokio::test]
    async fn resumes_or_ends_an_invalid_session_as_discord_says() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        peer.send(json!({"op": INVALID_SESSION, "d": true})).await;
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        assert_eq!(peer.command().await["op"], RESUME);

        // Discord won't resume it: the session ends, to identify again.
        peer.send(json!({"op": INVALID_SESSION, "d": false})).await;
        let error = next(&mut gateway).await.err().unwrap();
        assert!(error.downcast_ref::<Invalidated>().is_some(), "{error:#}");
        // Later commands say why.
        let error = gateway.subscribe("guild", None).await.unwrap_err();
        assert!(error.to_string().contains("stopped"), "{error:#}");
    }

    #[test]
    fn close_codes_resume_identify_again_or_end() {
        let closed = |code| Closed {
            code,
            reason: String::new(),
        };
        for code in [1000, 1001, 1006, 4000, 4001, 4002, 4003, 4005, 4008] {
            assert!(!closed(code).ends_session(), "{code} resumes");
        }
        for code in [4007, 4009] {
            assert!(closed(code).ends_session(), "{code} identifies again");
            assert!(!closed(code).is_final(), "{code} identifies again");
        }
        for code in [4004, 4010, 4011, 4012, 4013, 4014] {
            assert!(closed(code).is_final(), "{code} stops");
        }
    }

    #[tokio::test]
    async fn close_codes_reach_the_session_when_it_cant_resume() {
        let discord = Discord::new().await;

        // A close that resumes.
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        peer.close(4000).await;
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        assert_eq!(peer.command().await["op"], RESUME);

        // A timed out session identifies again.
        peer.close(4009).await;
        let error = next(&mut gateway).await.err().unwrap();
        let closed = error.downcast_ref::<Closed>().expect("closed");
        assert_eq!(closed.code, 4009);
        assert!(!closed.is_final());

        // A refused login stops.
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        peer.close(4004).await;
        let error = next(&mut gateway).await.err().unwrap();
        assert!(error.downcast_ref::<Closed>().is_some_and(Closed::is_final));
    }

    #[tokio::test]
    async fn a_session_that_cant_resume_ends_after_a_few_tries() {
        let discord = Discord::new().await;
        let (mut gateway, peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        drop(peer);
        // The first try goes at once and is refused; the rest find no answer.
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        assert_eq!(peer.command().await["op"], RESUME);
        drop(peer);
        drop(discord);
        let error = timeout(Duration::from_secs(20), gateway.next())
            .await
            .expect("the session still waits")
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("could not resume"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn opening_and_hello_time_out() {
        // A server that takes the connection and says nothing.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let silent = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let started = Instant::now();
        let error = Gateway::connect_to(&url, "", json!({}), &mut Reconnects::default(), limiter())
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("didn't answer"), "{error:#}");
        assert!(started.elapsed() < IO_TIMEOUT * 2);
        silent.abort();

        // One that opens it and never greets.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let silent = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            std::future::pending::<()>().await;
        });
        let error = Gateway::connect_to(&url, "", json!({}), &mut Reconnects::default(), limiter())
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("didn't greet"), "{error:#}");
        silent.abort();
    }

    #[test]
    fn the_limiter_holds_commands_past_the_limit() {
        let mut limiter = Limiter::new(2, Duration::from_secs(1));
        let now = Instant::now();
        assert_eq!(limiter.free_at(now), now);
        limiter.sent.push_back(now);
        assert_eq!(limiter.free_at(now), now);
        limiter.sent.push_back(now + Duration::from_millis(100));
        assert_eq!(limiter.free_at(now), now + Duration::from_secs(1));
        let later = now + Duration::from_secs(1);
        assert_eq!(limiter.free_at(later), later, "the oldest one aged out");
        assert_eq!(limiter.sent.len(), 1);
    }

    #[tokio::test]
    async fn heartbeats_go_while_commands_wait_for_the_limit() {
        let discord = Discord::new().await;
        let window = Duration::from_millis(800);
        let interval = Duration::from_millis(100);
        // IDENTIFY took one of the two.
        let (mut gateway, mut peer) = discord.session(interval, Limiter::new(2, window)).await;
        let started = Instant::now();
        for guild in ["a", "b", "c"] {
            gateway.subscribe(guild, None).await.unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "sending waits"
        );

        let first = peer.command().await;
        assert_eq!(first["d"]["subscriptions"]["a"]["typing"], true);
        let heartbeats = peer.heartbeats;
        let second = peer.command().await;
        assert!(second["d"]["subscriptions"]["b"].is_object());
        assert!(
            started.elapsed() >= window / 2,
            "the second waited for IDENTIFY's to age out"
        );
        assert!(
            peer.heartbeats >= heartbeats + 2,
            "{} heartbeats went meanwhile",
            peer.heartbeats - heartbeats
        );
        let third = peer.command().await;
        assert!(third["d"]["subscriptions"]["c"].is_object());

        // The connection stayed up through it all.
        peer.dispatch("TYPING_START", json!({})).await;
        assert_eq!(next(&mut gateway).await.unwrap().event, Event::TypingStart);

        // An event Yapfast doesn't know passes through by name, with its data.
        peer.dispatch("GUILD_AUDIT_LOG_ENTRY_CREATE", json!({"id": "7"}))
            .await;
        let other = next(&mut gateway).await.unwrap();
        assert_eq!(
            other.event,
            Event::Other("GUILD_AUDIT_LOG_ENTRY_CREATE".into())
        );
        assert_eq!(other.data["id"], "7");
    }

    #[tokio::test]
    async fn unanswered_heartbeats_resume_the_session() {
        let discord = Discord::new().await;
        let interval = Duration::from_millis(100);
        let (_gateway, mut peer) = discord.session(interval, limiter()).await;
        let heartbeat = timeout(Duration::from_secs(5), peer.socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(heartbeat.to_text().unwrap().contains(r#""op":1"#));
        // No acknowledgement: by the next one, Yapfast connects again.
        let mut peer = discord.accept(SLOW_HEARTBEAT).await;
        assert_eq!(peer.command().await["op"], RESUME);
    }

    #[tokio::test]
    async fn heartbeat_after_sleep_schedules_from_now_not_past() {
        let discord = Discord::new().await;
        let (socket, mut peer) = tokio::join!(open(&discord.url), discord.accept(SLOW_HEARTBEAT));
        let (preview_tx, _preview) = watch::channel(PresencePreview::default());
        let (_commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();

        let interval = Duration::from_millis(150);
        // Simulate waking up from system sleep >2 heartbeat intervals past `next_heartbeat`.
        let connection = Connection {
            preview: preview_tx,
            external_pending: false,
            socket: socket.unwrap(),
            inflater: Inflater::default(),
            sequence: None,
            interval,
            next_heartbeat: Instant::now() - interval * 2,
            acked: true,
            token: std::sync::Arc::new(std::sync::RwLock::new("token".into())),
            session_id: Some("session".into()),
            resume_url: Some(discord.url.clone()),
            limiter: limiter(),
            presences: Limiter::new(PRESENCE_LIMIT, presence_window()),
            presence: None,
            last_presence: None,
            confirmed_presence: None,
            server_confirmed: false,
            awaiting_confirm: false,
            last_op3_written: None,
            timing: PresenceTiming::default(),
            resumes: 0,
        };
        let task = tokio::spawn(connection.run(commands_rx, events_tx));

        // First overdue heartbeat fires immediately.
        let heartbeat = timeout(Duration::from_secs(2), peer.socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(heartbeat.to_text().unwrap().contains(r#""op":1"#));
        // Wait 50ms before sending ACK: with the old `+= interval`, `next_heartbeat`
        // remained in the past and dropped the connection immediately before ACK arrived.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            events_rx.try_recv().is_err(),
            "connection must not drop while waiting for ACK after sleep"
        );
        peer.send(json!({"op": HEARTBEAT_ACK})).await;

        // Connection stays alive and sends the next heartbeat after the full interval.
        let next = timeout(Duration::from_secs(2), peer.socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(next.to_text().unwrap().contains(r#""op":1"#));
        task.abort();
    }

    #[test]
    fn reconnects_wait_longer_until_a_session_holds() {
        let mut reconnects = Reconnects::default();
        let lost = anyhow!("lost");
        let between = |wait: Duration, low: u64, high: u64| {
            assert!(
                wait >= Duration::from_millis(low) && wait <= Duration::from_millis(high),
                "{wait:?} not in {low}..={high} ms"
            );
        };
        between(reconnects.wait(&lost, None), 1_000, 2_000);
        between(reconnects.wait(&lost, None), 2_000, 4_000);
        // A session that ended within the minute doesn't start over.
        between(
            reconnects.wait(&lost, Some(Duration::from_secs(5))),
            4_000,
            8_000,
        );
        for _ in 0..10 {
            reconnects.wait(&lost, Some(Duration::from_secs(5)));
        }
        between(reconnects.wait(&lost, None), 30_000, 60_000);
        // One that held for a minute does.
        between(reconnects.wait(&lost, Some(STABLE)), 1_000, 2_000);

        // Ended sessions wait Discord's one to five seconds at first, then
        // longer.
        let mut reconnects = Reconnects::default();
        let invalidated = anyhow::Error::new(Invalidated);
        between(
            reconnects.wait(&invalidated, Some(Duration::ZERO)),
            1_000,
            5_000,
        );
        // 4, 8 and 16 s.
        for _ in 0..3 {
            reconnects.wait(&invalidated, Some(Duration::ZERO));
        }
        between(
            reconnects.wait(&invalidated, Some(Duration::ZERO)),
            16_000,
            32_000,
        );
    }

    #[test]
    fn identifies_stop_at_the_hourly_limit() {
        let mut reconnects = Reconnects::default();
        let now = Instant::now();
        for minute in 0..IDENTIFY_LIMIT as u64 {
            reconnects
                .identify(now + Duration::from_secs(minute * 60))
                .unwrap();
        }
        let refused = reconnects
            .identify(now + Duration::from_secs(30 * 60))
            .unwrap_err();
        assert!(refused.downcast_ref::<TooManyIdentifies>().is_some());
        // An hour after the first, one more may go.
        reconnects.identify(now + IDENTIFY_WINDOW).unwrap();
        assert!(reconnects.identify(now + IDENTIFY_WINDOW).is_err());
    }

    #[tokio::test]
    async fn connecting_counts_its_identify() {
        let discord = Discord::new().await;
        let mut reconnects = Reconnects::default();
        let now = Instant::now();
        for _ in 0..IDENTIFY_LIMIT {
            reconnects.identify(now).unwrap();
        }
        let accept = async {
            // Yapfast opens the connection, then sends nothing.
            let mut peer = discord.accept(SLOW_HEARTBEAT).await;
            timeout(Duration::from_millis(200), peer.socket.next()).await
        };
        let (connected, sent) = tokio::join!(
            Gateway::connect_to(&discord.url, "", json!({}), &mut reconnects, limiter()),
            accept,
        );
        let error = connected.err().unwrap();
        assert!(
            error.downcast_ref::<TooManyIdentifies>().is_some(),
            "{error:#}"
        );
        assert!(
            !matches!(sent, Ok(Some(Ok(Message::Text(_))))),
            "no IDENTIFY went"
        );
    }

    #[tokio::test]
    async fn member_requests_wait_as_long_as_discord_asks() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let users = ["1".to_owned()];
        gateway.request_members("a", &users, None).await.unwrap();
        assert_eq!(peer.command().await["op"], REQUEST_GUILD_MEMBERS);

        peer.dispatch(
            "RATE_LIMITED",
            json!({"opcode": REQUEST_GUILD_MEMBERS, "retry_after": 30.5, "meta": {"guild_id": "a"}}),
        )
        .await;
        assert_eq!(next(&mut gateway).await.unwrap().event, Event::RateLimited);
        assert!(gateway.members_held("a"));
        assert!(!gateway.members_held("b"));

        // Server a's request is held back; b's goes.
        gateway.request_members("a", &users, None).await.unwrap();
        gateway.search_members("a", "bo", 10, "n").await.unwrap();
        gateway.request_members("b", &users, None).await.unwrap();
        assert_eq!(peer.command().await["d"]["guild_id"], json!(["b"]));
    }

    #[tokio::test]
    async fn presence_updates_keep_to_discords_limit_and_the_latest_goes() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        for n in 0..PRESENCE_LIMIT {
            gateway.update_presence(json!({"n": n})).await.unwrap();
            assert_eq!(peer.command().await["d"]["n"], n);
        }
        // Past the limit, the later replaces the earlier while both wait.
        let held = Instant::now();
        gateway.update_presence(json!({"n": "held"})).await.unwrap();
        gateway
            .update_presence(json!({"n": "latest"}))
            .await
            .unwrap();
        assert_eq!(peer.command().await["d"]["n"], "latest");
        assert!(held.elapsed() >= presence_window() / 2);
    }

    #[tokio::test]
    async fn track_change_can_use_the_slot_reserved_from_cover_updates() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let activity = |track: &str, cover: &str| {
            json!({
                "status": "online",
                "activities": [{"type": 2, "name": "SoundCloud", "application_id": "42",
                    "details": track, "state": "Artist", "assets": {"large_image": cover},
                    "timestamps": {"start": 1000, "end": 124000}}]
            })
        };
        for n in 0..(PRESENCE_LIMIT - 1) {
            let presence = activity(&format!("Track {n}"), "old");
            gateway.update_presence(presence.clone()).await.unwrap();
            assert_eq!(peer.command().await["d"], presence);
        }

        let cover = activity(&format!("Track {}", PRESENCE_LIMIT - 2), "loaded");
        gateway.update_presence(cover).await.unwrap();
        assert!(
            timeout(Duration::from_millis(300), peer.command())
                .await
                .is_err()
        );

        let next = activity("New track", "new cover");
        gateway.update_presence(next.clone()).await.unwrap();
        let command = timeout(Duration::from_millis(850), peer.command())
            .await
            .expect("the track change must go before the rate limit window expires");
        assert_eq!(command["d"], next);

        let mut preview = gateway.presence_preview();
        let sent = preview
            .wait_for(|state| {
                state
                    .sent
                    .as_ref()
                    .is_some_and(|card| card.details.as_deref() == Some("New track"))
            })
            .await
            .unwrap()
            .sent
            .clone();
        let queued_at = Instant::now();
        let obsolete = activity("Another track", "another cover");
        gateway.update_presence(obsolete).await.unwrap();
        let mut paused = next;
        paused["activities"][0]["state"] = json!("Paused");
        paused["activities"][0]
            .as_object_mut()
            .unwrap()
            .remove("timestamps");
        gateway.update_presence(paused.clone()).await.unwrap();
        assert_eq!(
            preview.wait_for(|state| state.pending).await.unwrap().sent,
            sent
        );
        assert_eq!(peer.command().await["d"], paused);
        let state = preview.wait_for(|state| !state.pending).await.unwrap();
        let card = state.sent.as_ref().unwrap();
        assert_eq!(card.details.as_deref(), Some("New track"));
        assert_eq!(card.state.as_deref(), Some("Paused"));
        assert!(card.start.is_none() && card.end.is_none());
        eprintln!(
            "Coalesced pause to gateway peer with full limiter: {} ms",
            queued_at.elapsed().as_millis()
        );
    }

    /// Compresses payloads as Discord's gateway does, sharing one stream.
    fn deflated(zlib: &mut flate2::Compress, payload: &Value) -> Vec<u8> {
        let input = payload.to_string();
        let mut out = Vec::with_capacity(input.len() + 64);
        zlib.compress_vec(input.as_bytes(), &mut out, flate2::FlushCompress::Sync)
            .unwrap();
        assert!(out.ends_with(&FLUSHED));
        out
    }

    #[test]
    fn inflates_payloads_sharing_one_stream() {
        let mut zlib = flate2::Compress::new(flate2::Compression::default(), true);
        let mut inflater = Inflater::default();
        let hello = json!({"op": HELLO, "d": {"heartbeat_interval": 41250}});
        let first = deflated(&mut zlib, &hello);
        assert_eq!(inflater.push(&first).unwrap(), Some(hello));

        // A large payload, split across messages, refers back to the first.
        let ready = json!({"op": DISPATCH, "t": "READY", "d": {"guilds": vec!["heartbeat_interval"; 20_000]}});
        let second = deflated(&mut zlib, &ready);
        let (start, end) = second.split_at(second.len() / 2);
        assert_eq!(inflater.push(start).unwrap(), None);
        assert_eq!(inflater.push(end).unwrap(), Some(ready));
        assert_eq!(inflater.inflated.capacity(), 0, "a large buffer stays");

        assert!(inflater.push(b"not zlib\x00\x00\xff\xff").is_err());
    }

    #[tokio::test]
    async fn fast_cover_coalesces_slow_cover_sends_text_promptly_and_failed_write_keeps_sent() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let mut preview = gateway.presence_preview();

        // 1. Cold fast cover (~180ms, inside ARTWORK_COALESCE): pending track + cover coalesce into ONE OP 3!
        let fast_t0 = Instant::now();
        gateway
            .update_presence(json!({
                "_artwork_pending": true,
                "status": "online",
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "42",
                    "details": "Fast Cover Track",
                    "state": "Artist"
                }]
            }))
            .await
            .unwrap();
        assert!(
            preview
                .wait_for(|state| state.pending && state.sent.is_none())
                .await
                .is_ok()
        );

        tokio::time::sleep(Duration::from_millis(180)).await;
        gateway
            .update_presence(json!({
                "status": "online",
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "42",
                    "details": "Fast Cover Track",
                    "state": "Artist",
                    "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/fast.jpg"}
                }]
            }))
            .await
            .unwrap();

        let first_cmd = peer.command().await;
        let fast_sent_ms = fast_t0.elapsed().as_millis();
        assert!(first_cmd["d"].get("_artwork_pending").is_none());
        assert_eq!(
            first_cmd["d"]["activities"][0]["details"],
            "Fast Cover Track"
        );
        assert_eq!(
            first_cmd["d"]["activities"][0]["assets"]["large_image"],
            "mp:external/sig/https/i1.sndcdn.com/fast.jpg"
        );
        let fast_state = preview
            .wait_for(|state| !state.pending)
            .await
            .unwrap()
            .clone();
        assert_eq!(
            fast_state.sent.as_ref().unwrap().details.as_deref(),
            Some("Fast Cover Track")
        );
        eprintln!(
            "[gateway] fast cover coalesced into 1 send in {}ms",
            fast_sent_ms
        );

        // 2. Slow cover (>ARTWORK_COALESCE): track text sends after ARTWORK_COALESCE without cover, cover sends immediately on arrival.
        let slow_t0 = Instant::now();
        gateway
            .update_presence(json!({
                "_artwork_pending": true,
                "status": "online",
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "42",
                    "details": "Slow Cover Track",
                    "state": "Artist"
                }]
            }))
            .await
            .unwrap();
        let text_cmd = peer.command().await;
        let slow_text_ms = slow_t0.elapsed().as_millis();
        assert!(text_cmd["d"].get("_artwork_pending").is_none());
        assert_eq!(
            text_cmd["d"]["activities"][0]["details"],
            "Slow Cover Track"
        );
        assert!(text_cmd["d"]["activities"][0].get("assets").is_none());
        let expected_min = ARTWORK_COALESCE.as_millis().saturating_sub(50);
        let expected_max = ARTWORK_COALESCE.as_millis() + 300;
        assert!(
            (expected_min..expected_max).contains(&slow_text_ms),
            "slow cover text must send right after {}ms window, got {slow_text_ms}ms",
            ARTWORK_COALESCE.as_millis()
        );

        let cover_t0 = Instant::now();
        gateway
            .update_presence(json!({
                "status": "online",
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "42",
                    "details": "Slow Cover Track",
                    "state": "Artist",
                    "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/slow.jpg"}
                }]
            }))
            .await
            .unwrap();
        let cover_cmd = peer.command().await;
        let cover_send_ms = cover_t0.elapsed().as_millis();
        assert_eq!(
            cover_cmd["d"]["activities"][0]["assets"]["large_image"],
            "mp:external/sig/https/i1.sndcdn.com/slow.jpg"
        );
        assert!(
            cover_send_ms < 450,
            "resolved cover must send promptly after burst settle, got {cover_send_ms}ms"
        );
        let slow_sent = preview
            .wait_for(|state| {
                !state.pending
                    && state
                        .sent
                        .as_ref()
                        .and_then(|card| card.large_image.as_deref())
                        .is_some_and(|url| url.ends_with("/slow.jpg"))
            })
            .await
            .unwrap()
            .sent
            .clone();
        eprintln!(
            "[gateway] slow cover: text sent={}ms, cover delta={}ms",
            slow_text_ms, cover_send_ms
        );

        // 3. Failed write (abrupt socket close): last sent state remains intact while pending stays true!
        drop(peer);
        let accept_resumed = async {
            let mut resumed_peer = discord.accept(SLOW_HEARTBEAT).await;
            assert_eq!(resumed_peer.command().await["op"], RESUME);
            resumed_peer.dispatch("RESUMED", json!({})).await;
            resumed_peer
        };
        let (_, mut resumed_peer) = tokio::join!(
            async {
                gateway
                    .update_presence(json!({
                        "status": "online",
                        "activities": [{
                            "type": 2,
                            "name": "SoundCloud",
                            "application_id": "42",
                            "details": "After Disconnect",
                            "state": "Artist"
                        }]
                    }))
                    .await
                    .unwrap();
                // Snapshot before RESUMED completes must still hold Slow Cover Track, never After Disconnect!
                let during_failure = preview.borrow().clone();
                assert_eq!(during_failure.sent, slow_sent);
                assert_eq!(next(&mut gateway).await.unwrap().event, Event::Resumed);
            },
            accept_resumed
        );
        let delivered = resumed_peer.command().await;
        assert_eq!(
            delivered["d"]["activities"][0]["details"],
            "After Disconnect"
        );
        let final_state = preview
            .wait_for(|state| {
                !state.pending
                    && state
                        .sent
                        .as_ref()
                        .is_some_and(|card| card.details.as_deref() == Some("After Disconnect"))
            })
            .await
            .unwrap()
            .clone();
        assert_eq!(
            final_state.sent.unwrap().details.as_deref(),
            Some("After Disconnect")
        );
    }

    #[tokio::test]
    async fn settled_missing_cover_avoids_12s_hold_and_rapid_switches_track_earliest_legal_send() {
        let discord = Discord::new().await;
        let (socket, mut peer) = tokio::join!(open(&discord.url), discord.accept(SLOW_HEARTBEAT));
        let (preview_tx, preview) = watch::channel(PresencePreview::default());
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        // Simulate a 12-second remaining rate-limit window (e.g. 20s window started 8s ago):
        let long_window = Duration::from_secs(12);
        let connection = Connection {
            preview: preview_tx,
            external_pending: false,
            socket: socket.unwrap(),
            inflater: Inflater::default(),
            sequence: None,
            interval: SLOW_HEARTBEAT,
            next_heartbeat: Instant::now() + SLOW_HEARTBEAT,
            acked: true,
            token: std::sync::Arc::new(std::sync::RwLock::new("token".into())),
            session_id: Some("session".into()),
            resume_url: Some(discord.url.clone()),
            limiter: limiter(),
            presences: Limiter::new(PRESENCE_LIMIT, long_window),
            presence: None,
            last_presence: None,
            confirmed_presence: None,
            server_confirmed: false,
            awaiting_confirm: false,
            last_op3_written: None,
            timing: PresenceTiming::default(),
            resumes: 0,
        };
        let token = connection.token.clone();
        let task = tokio::spawn(connection.run(commands_rx, events_tx));
        let mut gateway = Gateway {
            token,
            presence_preview: preview.clone(),
            commands: commands_tx,
            events: events_rx,
            task,
            members_held: HashMap::new(),
        };

        let sc_card = |title: &str, state: &str, cover: Option<&str>| {
            let mut act = json!({
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": title,
                "state": state
            });
            if !state.starts_with("Paused") {
                act["timestamps"] = json!({"start": 1_000, "end": 73_000});
            }
            if let Some(cover) = cover {
                act["assets"] = json!({"large_image": cover});
            }
            json!({"status": "online", "activities": [act]})
        };

        // Fill 4 of 5 slots (`PRESENCE_LIMIT - 1`), with Track 3 sent WITHOUT cover:
        for n in 0..(PRESENCE_LIMIT - 1) {
            let cover = if n + 1 == PRESENCE_LIMIT - 1 {
                None
            } else {
                Some("mp:external/sig/https/i1.sndcdn.com/old.jpg")
            };
            let p = sc_card(&format!("Track {n}"), "Artist", cover);
            gateway.update_presence(p.clone()).await.unwrap();
            assert_eq!(peer.command().await["d"], p);
        }

        // Nearly full window (4/5 used, 12,000ms remaining on window):
        // Missing first cover for Track 3 arrives -> attaches immediately instead of waiting!
        let cover_enqueued = Instant::now();
        let with_cover = sc_card(
            "Track 3",
            "Artist",
            Some("mp:external/sig/https/i1.sndcdn.com/track3.jpg"),
        );
        gateway.update_presence(with_cover.clone()).await.unwrap();
        let sent_cover = tokio::time::timeout(Duration::from_secs(2), peer.command())
            .await
            .expect("missing cover attachment must not wait out the 12-second window");
        let cover_actual_ms = cover_enqueued.elapsed().as_millis();
        assert_eq!(sent_cover["d"], with_cover);
        assert!(
            cover_actual_ms < 200,
            "expected immediate cover attach instead of 12,000ms hold, got {cover_actual_ms}ms"
        );
        let _ = preview;
        eprintln!(
            "[gateway-12s-check] 4/5 nearly-full window (12000ms left): earliest_legal=0ms, actual_send={}ms (saved ~{}ms)",
            cover_actual_ms,
            12_000_u128.saturating_sub(cover_actual_ms)
        );

        // Full window check with 500ms window: record earliest_legal, actual_send, remaining_wait, and preview!
        let (mut gateway2, mut peer2) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let mut preview2 = gateway2.presence_preview();
        let window_ms = presence_window().as_millis();
        let first_batch_t0 = Instant::now();
        for n in 0..PRESENCE_LIMIT {
            let p = sc_card(
                &format!("Burst {n}"),
                "Artist",
                Some("mp:external/sig/https/i1.sndcdn.com/b.jpg"),
            );
            gateway2.update_presence(p.clone()).await.unwrap();
            assert_eq!(peer2.command().await["d"], p);
        }
        let elapsed_since_oldest = first_batch_t0.elapsed().as_millis();
        let earliest_legal_ms = window_ms.saturating_sub(elapsed_since_oldest);
        let rapid_t0 = Instant::now();
        for candidate in ["Skip A", "Skip B", "Final Paused"] {
            let state = if candidate == "Final Paused" {
                "Paused on 0:48"
            } else {
                "Artist"
            };
            gateway2
                .update_presence(sc_card(
                    candidate,
                    state,
                    Some("mp:external/sig/https/i1.sndcdn.com/final.jpg"),
                ))
                .await
                .unwrap();
        }
        // Preview still holds `Burst 4` with `pending == true` while throttled:
        let held_preview = preview2.wait_for(|s| s.pending).await.unwrap().clone();
        assert_eq!(
            held_preview.sent.as_ref().unwrap().details.as_deref(),
            Some("Burst 4")
        );

        let coalesced_cmd = peer2.command().await;
        let actual_send_ms = rapid_t0.elapsed().as_millis();
        assert_eq!(
            coalesced_cmd["d"]["activities"][0]["details"],
            "Final Paused"
        );
        assert_eq!(
            coalesced_cmd["d"]["activities"][0]["state"],
            "Paused on 0:48"
        );
        assert!(
            coalesced_cmd["d"]["activities"][0]
                .get("timestamps")
                .is_none()
        );
        let confirmed_preview = preview2.wait_for(|s| !s.pending).await.unwrap().clone();
        assert_eq!(
            confirmed_preview.sent.as_ref().unwrap().details.as_deref(),
            Some("Final Paused")
        );
        assert_eq!(
            confirmed_preview.sent.as_ref().unwrap().state.as_deref(),
            Some("Paused on 0:48")
        );
        eprintln!(
            "[gateway-full-window] 5/5 full window: earliest_legal={}ms, actual_send={}ms, extra_wait={}ms",
            earliest_legal_ms,
            actual_send_ms,
            actual_send_ms.saturating_sub(earliest_legal_ms)
        );
    }

    #[tokio::test]
    async fn failed_artwork_lookup_clears_update_pending_without_duplicate_send() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let mut preview = gateway.presence_preview();

        let pending_payload = json!({
            "since": null,
            "activities": [{
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": "Coverless Track",
                "state": "Artist",
                "_artwork_pending": true
            }],
            "status": "online",
            "afk": false
        });
        let settled_payload = json!({
            "since": null,
            "activities": [{
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": "Coverless Track",
                "state": "Artist"
            }],
            "status": "online",
            "afk": false
        });

        gateway.update_presence(pending_payload).await.unwrap();
        let sent = tokio::time::timeout(Duration::from_secs(2), peer.command())
            .await
            .expect("initial presence should be sent after coalesce window");
        assert_eq!(sent["d"], settled_payload);
        // Artwork lookup is still in flight so preview reports pending.
        let while_pending = preview
            .wait_for(|p| p.sent.is_some() && p.pending)
            .await
            .unwrap()
            .clone();
        assert!(while_pending.pending);

        // External lookup fails and RPC republishes the exact same payload without `_artwork_pending`.
        gateway.update_presence(settled_payload).await.unwrap();
        let cleared =
            tokio::time::timeout(Duration::from_secs(1), preview.wait_for(|p| !p.pending))
                .await
                .expect("republishing without _artwork_pending must clear pending")
                .unwrap()
                .clone();
        assert!(!cleared.pending);
        assert_eq!(
            cleared.sent.as_ref().unwrap().details.as_deref(),
            Some("Coverless Track")
        );
        // Must not emit a duplicate PRESENCE_UPDATE packet to Discord.
        assert!(
            tokio::time::timeout(Duration::from_millis(120), peer.command())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn track_change_pause_and_seek_send_immediately_on_free_slot_and_flag_burst_limit() {
        let discord = Discord::new().await;
        let (mut gateway, mut peer) = discord.session(SLOW_HEARTBEAT, limiter()).await;
        let mut preview = gateway.presence_preview();

        let track = |title: &str, start: u64, end: u64, cover_pending: bool| {
            let mut card = json!({
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": title,
                "state": "Artist",
                "timestamps": {"start": start, "end": end}
            });
            if cover_pending {
                card["_artwork_pending"] = json!(true);
            }
            json!({
                "since": null,
                "activities": [card],
                "status": "online",
                "afk": false
            })
        };

        // 1. Track change with cold cover holds for ARTWORK_COALESCE, then sends cleanly if cover didn't arrive.
        let t0 = Instant::now();
        gateway
            .update_presence(track("Track A", 1_800_000_000_000, 1_800_000_180_000, true))
            .await
            .unwrap();
        let cmd = timeout(Duration::from_millis(1100), peer.command())
            .await
            .expect("track change with cold cover must dispatch after coalesce budget");
        assert_eq!(cmd["d"]["activities"][0]["details"], "Track A");
        let cold_ms = t0.elapsed().as_millis();
        let expected_min = ARTWORK_COALESCE.as_millis().saturating_sub(50);
        let expected_max = ARTWORK_COALESCE.as_millis() + 300;
        assert!(
            (expected_min..expected_max).contains(&cold_ms),
            "cold track send expected ~{}ms, got {cold_ms}ms",
            ARTWORK_COALESCE.as_millis()
        );

        // 2. Seek on the same track (used=1) sends immediately (< 80ms).
        let t1 = Instant::now();
        gateway
            .update_presence(track(
                "Track A",
                1_800_000_030_000,
                1_800_000_210_000,
                false,
            ))
            .await
            .unwrap();
        let cmd = timeout(Duration::from_millis(100), peer.command())
            .await
            .expect("seek on free slot must dispatch immediately");
        assert_eq!(
            cmd["d"]["activities"][0]["timestamps"]["start"],
            1_800_000_030_000_u64
        );
        assert!(t1.elapsed() < Duration::from_millis(80));

        // 3. Pause (used=2) applies light 250ms burst debounce and dispatches cleanly.
        let t2 = Instant::now();
        let paused = json!({
            "since": null,
            "activities": [{
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": "Track A",
                "state": "Paused on 0:17"
            }],
            "status": "online",
            "afk": false
        });
        gateway.update_presence(paused).await.unwrap();
        let cmd = timeout(Duration::from_millis(450), peer.command())
            .await
            .expect("pause must dispatch after 250ms burst debounce");
        assert_eq!(cmd["d"]["activities"][0]["state"], "Paused on 0:17");
        assert!(cmd["d"]["activities"][0].get("timestamps").is_none());
        assert!(t2.elapsed() < Duration::from_millis(450));

        // 4. Fill remaining slots (used=3 -> 350ms, used=4 -> 500ms) -> 5th slot STILL sends within 650ms!
        gateway
            .update_presence(track(
                "Track B",
                1_800_000_000_000,
                1_800_000_180_000,
                false,
            ))
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_millis(600), peer.command())
                .await
                .expect("4th slot track must dispatch")["d"]["activities"][0]["details"],
            "Track B"
        );

        let t_seek_last = Instant::now();
        gateway
            .update_presence(track(
                "Track B",
                1_800_000_050_000,
                1_800_000_230_000,
                false,
            ))
            .await
            .unwrap();
        let cmd = timeout(Duration::from_millis(750), peer.command())
            .await
            .expect("seek on the 5th slot must dispatch after settle");
        assert_eq!(
            cmd["d"]["activities"][0]["timestamps"]["start"],
            1_800_000_050_000_u64
        );
        assert!(t_seek_last.elapsed() < Duration::from_millis(750));

        // 5. 6th update within the window genuinely hits Discord's 5/20s limit -> rate_limited=true, then clears once flushed.
        gateway
            .update_presence(track(
                "Track C",
                1_800_000_000_000,
                1_800_000_180_000,
                false,
            ))
            .await
            .unwrap();
        let limited = timeout(
            Duration::from_millis(200),
            preview.wait_for(|p| p.rate_limited),
        )
        .await
        .expect("burst past 5/20s should mark rate_limited")
        .unwrap()
        .clone();
        assert!(limited.rate_limited && limited.pending);
        assert_eq!(
            peer.command().await["d"]["activities"][0]["details"],
            "Track C"
        );
        let cleared = timeout(
            Duration::from_secs(1),
            preview.wait_for(|p| !p.rate_limited && !p.pending),
        )
        .await
        .expect("rate_limited must clear after flush")
        .unwrap()
        .clone();
        assert!(!cleared.rate_limited);
        assert_eq!(
            cleared.sent.as_ref().unwrap().details.as_deref(),
            Some("Track C")
        );
    }

    #[tokio::test]
    async fn burst_skip_collapses_intermediate_tracks_and_resets_artwork_deadline() {
        let discord = Discord::new().await;
        let (socket, mut peer) = tokio::join!(open(&discord.url), discord.accept(SLOW_HEARTBEAT));
        let (preview_tx, _preview) = watch::channel(PresencePreview::default());
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let connection = Connection {
            preview: preview_tx,
            external_pending: false,
            socket: socket.unwrap(),
            inflater: Inflater::default(),
            sequence: None,
            interval: SLOW_HEARTBEAT,
            next_heartbeat: Instant::now() + SLOW_HEARTBEAT,
            acked: true,
            token: std::sync::Arc::new(std::sync::RwLock::new("token".into())),
            session_id: Some("session".into()),
            resume_url: Some(discord.url.clone()),
            limiter: limiter(),
            presences: Limiter::new(PRESENCE_LIMIT, Duration::from_secs(20)),
            presence: None,
            last_presence: None,
            confirmed_presence: None,
            server_confirmed: false,
            awaiting_confirm: false,
            last_op3_written: None,
            timing: PresenceTiming::default(),
            resumes: 0,
        };
        let token = connection.token.clone();
        let task = tokio::spawn(connection.run(commands_rx, events_tx));
        let mut gateway = Gateway {
            token,
            presence_preview: watch::channel(PresencePreview::default()).1,
            commands: commands_tx,
            events: events_rx,
            task,
            members_held: HashMap::new(),
        };

        let track = |title: &str, cover: Option<&str>, pending: bool| {
            let mut card = json!({
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": title,
                "state": "Artist",
                "timestamps": {"start": 1_800_000_000_000_u64, "end": 1_800_000_180_000_u64}
            });
            if let Some(cover) = cover {
                card["assets"] = json!({"large_image": cover});
            }
            if pending {
                card["_artwork_pending"] = json!(true);
            }
            json!({"since": null, "activities": [card], "status": "online", "afk": false})
        };

        // First two switches use slots 1 & 2 cleanly (1 OP 3 each, immediately with cover).
        for (title, cover) in [
            ("Song 1", "mp:external/sig/https/i1.sndcdn.com/1.jpg"),
            ("Song 2", "mp:external/sig/https/i1.sndcdn.com/2.jpg"),
        ] {
            gateway
                .update_presence(track(title, None, true))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
            gateway
                .update_presence(track(title, Some(cover), false))
                .await
                .unwrap();
            let sent = timeout(Duration::from_millis(200), peer.command())
                .await
                .expect("track with resolved cover must emit one OP 3 immediately");
            assert_eq!(sent["d"]["activities"][0]["details"], title);
            assert_eq!(sent["d"]["activities"][0]["assets"]["large_image"], cover);
        }

        // Now user rapidly clicks Next 6 times in ~600ms (used=2 triggers 250ms burst debounce):
        // intermediate tracks must collapse and NEVER exhaust the 5/20s window!
        let burst_t0 = Instant::now();
        for idx in 3..=8 {
            let title = format!("Burst {idx}");
            gateway
                .update_presence(track(&title, None, true))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Final track cover resolves 120ms later:
        let final_cover = "mp:external/sig/https/i1.sndcdn.com/8.jpg";
        tokio::time::sleep(Duration::from_millis(120)).await;
        gateway
            .update_presence(track("Burst 8", Some(final_cover), false))
            .await
            .unwrap();

        let final_sent = timeout(Duration::from_millis(500), peer.command())
            .await
            .expect("final burst track must ship promptly with cover instead of hitting 20s limit");
        assert_eq!(final_sent["d"]["activities"][0]["details"], "Burst 8");
        assert_eq!(
            final_sent["d"]["activities"][0]["assets"]["large_image"],
            final_cover
        );
        assert!(
            burst_t0.elapsed() < Duration::from_millis(1_500),
            "burst skip took too long: {}ms",
            burst_t0.elapsed().as_millis()
        );
        // No stale intermediate track may leak afterward.
        assert!(
            timeout(Duration::from_millis(200), peer.command())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sessions_replace_drives_confirmed_preview_even_when_discord_drops_cover_or_update() {
        let discord = Discord::new().await;
        let mut reconnects = Reconnects::default();
        let (gateway, mut peer) = tokio::join!(
            Gateway::connect_to(
                &discord.url,
                "token",
                json!({"status": "online", "activities": []}),
                &mut reconnects,
                limiter(),
            ),
            async {
                let mut peer = discord.accept(SLOW_HEARTBEAT).await;
                assert_eq!(peer.command().await["op"], IDENTIFY);
                peer.dispatch(
                    "READY",
                    json!({
                        "session_id": "sess-own",
                        "resume_gateway_url": discord.url,
                        "sessions": [{
                            "session_id": "sess-own",
                            "status": "online",
                            "activities": [],
                            "client_info": {"client": "desktop", "os": "windows"}
                        }]
                    }),
                )
                .await;
                peer
            }
        );
        let (mut gateway, _) = gateway.unwrap();
        let mut preview = gateway.presence_preview();

        // READY with `sessions` establishes server_confirmed mode with empty activities.
        let initial = preview
            .wait_for(|p| p.server_confirmed && p.sent.is_none())
            .await
            .unwrap()
            .clone();
        assert!(initial.server_confirmed);
        assert!(initial.sent.is_none());

        // Write OP 3 for Track A with cover: until SESSIONS_REPLACE arrives, preview stays empty (no optimistic lie).
        gateway
            .update_presence(json!({
                "status": "online",
                "afk": false,
                "since": null,
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "1090770350251458592",
                    "details": "Track A",
                    "state": "Artist",
                    "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/a.jpg"}
                }]
            }))
            .await
            .unwrap();
        let op3_a = peer.command().await;
        assert_eq!(op3_a["d"]["activities"][0]["details"], "Track A");
        let awaiting = preview.wait_for(|p| p.pending).await.unwrap().clone();
        assert!(
            awaiting.sent.is_none(),
            "must not optimistically show Track A before SESSIONS_REPLACE confirms it"
        );

        // Discord confirms Track A WITHOUT large_image (e.g. stripped/rejected cover):
        // preview must show Track A without external cover, matching other users' view.
        peer.dispatch(
            "SESSIONS_REPLACE",
            json!([{
                "session_id": "sess-own",
                "status": "online",
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "1090770350251458592",
                    "details": "Track A",
                    "state": "Artist"
                }],
                "client_info": {"client": "desktop", "os": "windows"}
            }]),
        )
        .await;
        let confirmed_a = preview
            .wait_for(|p| {
                !p.pending
                    && p.sent
                        .as_ref()
                        .is_some_and(|a| a.details.as_deref() == Some("Track A"))
            })
            .await
            .unwrap()
            .clone();
        assert_eq!(
            confirmed_a.sent.as_ref().unwrap().large_image.as_deref(),
            Some("discord-app-icon:1090770350251458592")
        );

        // Write OP 3 for Track B, but Discord drops it (no SESSIONS_REPLACE):
        // preview stays on Track A rather than faking Track B!
        gateway
            .update_presence(json!({
                "status": "online",
                "afk": false,
                "since": null,
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "1090770350251458592",
                    "details": "Track B",
                    "state": "Artist",
                    "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/b.jpg"}
                }]
            }))
            .await
            .unwrap();
        let op3_b = peer.command().await;
        assert_eq!(op3_b["d"]["activities"][0]["details"], "Track B");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            preview.borrow().sent.as_ref().unwrap().details.as_deref(),
            Some("Track A")
        );

        // Once Discord confirms Track B with cover via SESSIONS_REPLACE, preview flips immediately.
        peer.dispatch(
            "SESSIONS_REPLACE",
            json!([
                {
                    "session_id": "all",
                    "status": "online",
                    "activities": [{
                        "type": 2,
                        "name": "SoundCloud",
                        "application_id": "1090770350251458592",
                        "details": "Track B",
                        "state": "Artist",
                        "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/b.jpg"}
                    }],
                    "client_info": {"client": "unknown", "os": "other"}
                },
                {
                    "session_id": "sess-own",
                    "status": "online",
                    "activities": [{
                        "type": 2,
                        "name": "SoundCloud",
                        "application_id": "1090770350251458592",
                        "details": "Track B",
                        "state": "Artist",
                        "assets": {"large_image": "mp:external/sig/https/i1.sndcdn.com/b.jpg"}
                    }],
                    "client_info": {"client": "desktop", "os": "windows"}
                }
            ]),
        )
        .await;
        let confirmed_b = preview
            .wait_for(|p| {
                !p.pending
                    && p.sent
                        .as_ref()
                        .is_some_and(|a| a.details.as_deref() == Some("Track B"))
            })
            .await
            .unwrap()
            .clone();
        assert!(
            confirmed_b
                .sent
                .as_ref()
                .unwrap()
                .large_image
                .as_deref()
                .is_some_and(|url| url.ends_with("/b.jpg"))
        );
    }

    #[tokio::test]
    async fn cover_attach_for_active_track_bypasses_burst_debounce() {
        let discord = Discord::new().await;
        let mut reconnects = Reconnects::default();
        let (gateway, mut peer) = tokio::join!(
            Gateway::connect_to(
                &discord.url,
                "token",
                json!({"status": "online", "activities": []}),
                &mut reconnects,
                limiter(),
            ),
            async {
                let mut peer = discord.accept(SLOW_HEARTBEAT).await;
                assert_eq!(peer.command().await["op"], IDENTIFY);
                peer.dispatch(
                    "READY",
                    json!({
                        "session_id": "sess-cover",
                        "resume_gateway_url": discord.url,
                    }),
                )
                .await;
                peer
            }
        );
        let (mut gateway, _) = gateway.unwrap();

        let track = |name: &str, cover: Option<&str>| {
            let mut act = json!({
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": name,
                "state": "Artist",
            });
            if let Some(img) = cover {
                act["assets"] = json!({"large_image": img});
            }
            json!({
                "status": "online",
                "afk": false,
                "since": null,
                "activities": [act],
            })
        };

        // Use 2 slots in the 20s window so a normal track switch would incur 250ms burst debounce.
        gateway
            .update_presence(track("Warmup 1", None))
            .await
            .unwrap();
        assert_eq!(
            peer.command().await["d"]["activities"][0]["details"],
            "Warmup 1"
        );
        gateway
            .update_presence(track("Track Cover", None))
            .await
            .unwrap();
        assert_eq!(
            peer.command().await["d"]["activities"][0]["details"],
            "Track Cover"
        );

        // Attaching a cover to the already-sent Track Cover must bypass burst debounce (< 120ms).
        let started = Instant::now();
        gateway
            .update_presence(track(
                "Track Cover",
                Some("mp:external/sig/https/i1.sndcdn.com/cover.jpg"),
            ))
            .await
            .unwrap();
        let op3 = tokio::time::timeout(Duration::from_millis(150), peer.command())
            .await
            .expect("cover attachment must not be stalled by burst_debounce");
        assert!(started.elapsed() < Duration::from_millis(150));
        assert_eq!(
            op3["d"]["activities"][0]["assets"]["large_image"],
            "mp:external/sig/https/i1.sndcdn.com/cover.jpg"
        );
    }

    #[test]
    fn inflate_near_max_payload_returns_error_without_clamp_panic() {
        use flate2::{Compress, Compression, FlushCompress};
        let mut comp = Compress::new(Compression::best(), true);
        let input = vec![0u8; 64 * 1024];
        let mut compressed = Vec::with_capacity(4096);
        comp.compress_vec(&input, &mut compressed, FlushCompress::Sync)
            .unwrap();
        let mut zlib = flate2::Decompress::new(true);
        // Simulate an output buffer already within <32 KiB of max_payload (where clamp(32KiB, rem) panicked).
        let cap = 40 * 1024;
        let mut out = vec![0u8; cap - 1024];
        let res = inflate_capped(&mut zlib, &compressed, &mut out, cap);
        assert!(
            res.is_err(),
            "oversized inflation must return Err, not panic"
        );
    }

    #[tokio::test]
    async fn unrelated_sessions_replace_does_not_confirm_newer_op3_and_rapid_switches_coalesce() {
        let discord = Discord::new().await;
        let mut reconnects = Reconnects::default();
        let (gateway, mut peer) = tokio::join!(
            Gateway::connect_to(
                &discord.url,
                "token",
                json!({"status": "online", "activities": []}),
                &mut reconnects,
                limiter(),
            ),
            async {
                let mut peer = discord.accept(SLOW_HEARTBEAT).await;
                assert_eq!(peer.command().await["op"], IDENTIFY);
                peer.dispatch(
                    "READY",
                    json!({
                        "session_id": "sess-confirm",
                        "resume_gateway_url": discord.url,
                        "sessions": [{
                            "session_id": "sess-confirm",
                            "status": "online",
                            "client_info": {"client": "desktop"},
                            "activities": [],
                        }],
                    }),
                )
                .await;
                peer
            }
        );
        let (mut gateway, _) = gateway.unwrap();
        let mut preview = gateway.presence_preview();

        let track = |name: &str, cover: Option<&str>| {
            let mut act = json!({
                "type": 2,
                "name": "SoundCloud",
                "application_id": "1090770350251458592",
                "details": name,
                "state": "Artist",
            });
            if let Some(img) = cover {
                act["assets"] = json!({"large_image": img});
            }
            json!({
                "status": "online",
                "afk": false,
                "since": null,
                "activities": [act],
            })
        };

        // Send Track B via OP 3.
        gateway
            .update_presence(track("Track B", None))
            .await
            .unwrap();
        let op3 = peer.command().await;
        assert_eq!(op3["d"]["activities"][0]["details"], "Track B");

        // An unrelated SESSIONS_REPLACE still carrying stale Track A must NOT confirm Track B!
        peer.dispatch(
            "SESSIONS_REPLACE",
            json!([{
                "session_id": "sess-confirm",
                "status": "online",
                "client_info": {"client": "desktop"},
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "1090770350251458592",
                    "details": "Track A",
                    "state": "Artist",
                }],
            }]),
        )
        .await;
        let _ = gateway.next().await.unwrap();
        let snap = preview.borrow_and_update().clone();
        assert!(
            snap.pending,
            "stale SESSIONS_REPLACE must keep pending=true"
        );
        assert!(
            !snap.confirmed_matches_latest,
            "stale SESSIONS_REPLACE must not mark confirmed_matches_latest"
        );

        for foreign in ["all", "another-session"] {
            peer.dispatch(
                "SESSIONS_REPLACE",
                json!([{
                "session_id":foreign,"status":"online","client_info":{"client":"desktop"},
                "activities":op3["d"]["activities"],
            },{"session_id":"sess-confirm","status":"online","activities":[]}]),
            )
            .await;
            let _ = gateway.next().await.unwrap();
            let snap = preview.borrow_and_update().clone();
            assert!(snap.pending && !snap.confirmed_matches_latest);
            assert!(snap.timing.written.is_some() && snap.timing.confirmed.is_none());
        }
        // Matching SESSIONS_REPLACE for Track B confirms it honestly.
        peer.dispatch(
            "SESSIONS_REPLACE",
            json!([{
                "session_id": "sess-confirm",
                "status": "online",
                "client_info": {"client": "desktop"},
                "activities": [{
                    "type": 2,
                    "name": "SoundCloud",
                    "application_id": "1090770350251458592",
                    "details": "Track B",
                    "state": "Artist",
                }],
            }]),
        )
        .await;
        let _ = gateway.next().await.unwrap();
        let snap = preview.borrow_and_update().clone();
        assert!(!snap.pending);
        assert!(snap.server_confirmed);
        assert!(snap.confirmed_matches_latest);
        assert!(
            snap.timing.confirmed >= snap.timing.written
                && snap.timing.written >= snap.timing.queued
        );
    }
}
