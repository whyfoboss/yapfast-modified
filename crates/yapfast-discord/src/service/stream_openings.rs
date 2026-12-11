//! Streams being started or watched: each waits for Discord to name its
//! server, or gives up after a while.

use std::{collections::HashMap, pin::Pin};

use anyhow::{Result, anyhow};
use serde_json::Value;
use tokio::{
    sync::oneshot,
    time::{Duration, Instant, Sleep},
};

use super::{server, tracker::Tracker};
use crate::{
    event::Event,
    gateway::{Dispatch, Gateway},
    stream::{self, Opening, StreamServer},
};

/// How long a stream waits for Discord to assign its server.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound to wait for Discord's `STREAM_DELETE` echo after sending `op 19`
/// during a rewatch reset before sending `op 20` (`STREAM_WATCH`).
const RESET_DELETE_WAIT: Duration = Duration::from_millis(300);
/// How long an expected `op 19` (`STREAM_DELETE`) echo remains eligible to be
/// swallowed after sending `delete_stream`, independent of `waiting` timers.
const EXPECTED_DELETE_TTL: Duration = Duration::from_secs(3);

/// The streams waiting for their server, by stream key.
pub(super) struct StreamOpenings {
    waiting: HashMap<String, PendingStream>,
    expected_deletes: HashMap<String, (u32, Instant)>,
    next_deadline: Pin<Box<Sleep>>,
}

/// A stream started or watched, waiting for its server.
struct PendingStream {
    guild: String,
    reply: oneshot::Sender<Result<StreamServer>>,
    opening: Opening,
    deadline: Instant,
    /// When `Some`, `op 19` was sent and `op 20` will be sent as soon as
    /// `STREAM_DELETE` arrives or this instant elapses.
    send_watch_at: Option<Instant>,
    /// Watching may reuse `tracker.stream_rtc_server(key)` when Discord skips
    /// `STREAM_CREATE`, whereas `go_live` always allocates a fresh RTC server.
    allow_rtc_fallback: bool,
}

impl StreamOpenings {
    pub(super) fn new() -> Self {
        Self {
            waiting: HashMap::new(),
            expected_deletes: HashMap::new(),
            next_deadline: Box::pin(tokio::time::sleep(OPEN_TIMEOUT)),
        }
    }

    fn prune_expected_deletes(&mut self, now: Instant) {
        self.expected_deletes
            .retain(|_, (count, expires_at)| *count > 0 && *expires_at > now);
    }

    fn expect_delete(&mut self, key: &str, now: Instant) {
        self.prune_expected_deletes(now);
        let expires_at = now + EXPECTED_DELETE_TTL;
        self.expected_deletes
            .entry(key.to_owned())
            .and_modify(|(count, expiry)| {
                *count = count.saturating_add(1);
                *expiry = expires_at;
            })
            .or_insert((1, expires_at));
    }

    pub(super) fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn reschedule(&mut self) {
        if let Some(earliest) = self
            .waiting
            .values()
            .map(|pending| {
                pending
                    .send_watch_at
                    .map_or(pending.deadline, |at| at.min(pending.deadline))
            })
            .min()
        {
            self.next_deadline.as_mut().reset(earliest);
        }
    }

    /// Starts sharing to the voice channel this account is in.
    pub(super) async fn go_live(
        &mut self,
        gateway: &mut Gateway,
        tracker: &Tracker,
        guild: String,
        channel: String,
        reply: oneshot::Sender<Result<StreamServer>>,
    ) -> Result<()> {
        if reply.is_closed() {
            return Ok(());
        }
        if tracker
            .voice_channel(&guild)
            .is_none_or(|current| current != channel)
        {
            let _ = reply.send(Err(anyhow!("Join the call before going live.")));
            return Ok(());
        }
        let key = stream::key(&guild, &channel, &tracker.me);
        self.wait_with_options(
            key.clone(),
            guild.clone(),
            reply,
            "Going live again replaced this attempt.",
            OPEN_TIMEOUT,
            false,
        );
        // Unpaused straight away, as Discord-video-stream
        // does: viewers of a paused stream get no video.
        match gateway.create_stream(server(&guild), &channel).await {
            Ok(()) => gateway.pause_stream(&key, false).await,
            Err(error) => Err(error),
        }
    }

    /// Starts watching a stream in the voice channel this account is in.
    /// When `reset` is true, sends `op 19` (`STREAM_DELETE`) first so real
    /// Discord tears down any stale viewer session before `op 20` (`STREAM_WATCH`).
    pub(super) async fn watch(
        &mut self,
        gateway: &mut Gateway,
        tracker: &Tracker,
        stream_key: String,
        reset: bool,
        reply: oneshot::Sender<Result<StreamServer>>,
    ) -> Result<()> {
        match stream::parse(&stream_key) {
            Some((guild, channel, _)) if tracker.voice_channel(guild) == Some(channel) => {
                let guild = guild.to_owned();
                if reset {
                    self.wait_for_reset(
                        stream_key.clone(),
                        guild,
                        reply,
                        "Watching again replaced this attempt.",
                        OPEN_TIMEOUT,
                        RESET_DELETE_WAIT,
                    );
                    gateway.delete_stream(&stream_key).await
                } else {
                    self.wait(
                        stream_key.clone(),
                        guild,
                        reply,
                        "Watching again replaced this attempt.",
                    );
                    gateway.watch_stream(&stream_key).await
                }
            }
            Some(_) => {
                let _ = reply.send(Err(anyhow!("Join the call to watch its streams.")));
                Ok(())
            }
            None => {
                let _ = reply.send(Err(anyhow!(
                    "That isn't a stream Yapfast knows how to watch."
                )));
                Ok(())
            }
        }
    }

    fn wait(
        &mut self,
        key: String,
        guild: String,
        reply: oneshot::Sender<Result<StreamServer>>,
        replaced: &str,
    ) {
        self.wait_with_options(key, guild, reply, replaced, OPEN_TIMEOUT, true);
    }

    #[cfg(test)]
    fn wait_with_timeout(
        &mut self,
        key: String,
        guild: String,
        reply: oneshot::Sender<Result<StreamServer>>,
        replaced: &str,
        timeout: Duration,
    ) {
        self.wait_with_options(key, guild, reply, replaced, timeout, true);
    }

    fn wait_with_options(
        &mut self,
        key: String,
        guild: String,
        reply: oneshot::Sender<Result<StreamServer>>,
        replaced: &str,
        timeout: Duration,
        allow_rtc_fallback: bool,
    ) {
        let waiting = PendingStream {
            guild,
            reply,
            opening: Opening::default(),
            deadline: Instant::now() + timeout,
            send_watch_at: None,
            allow_rtc_fallback,
        };
        if let Some(previous) = self.waiting.insert(key, waiting) {
            let _ = previous.reply.send(Err(anyhow!("{replaced}")));
        }
        self.reschedule();
    }

    fn wait_for_reset(
        &mut self,
        key: String,
        guild: String,
        reply: oneshot::Sender<Result<StreamServer>>,
        replaced: &str,
        timeout: Duration,
        delete_wait: Duration,
    ) {
        let now = Instant::now();
        self.expect_delete(&key, now);
        let waiting = PendingStream {
            guild,
            reply,
            opening: Opening::default(),
            deadline: now + timeout,
            send_watch_at: Some(now + delete_wait),
            allow_rtc_fallback: true,
        };
        if let Some(previous) = self.waiting.insert(key, waiting) {
            let _ = previous.reply.send(Err(anyhow!("{replaced}")));
        }
        self.reschedule();
    }

    /// Consumes a `STREAM_DELETE` triggered by our own `op 19` (`delete_stream`).
    /// Returns `Some(Some(key))` when `op 20` (`STREAM_WATCH`) should be sent
    /// immediately, `Some(None)` if our own echo should be swallowed without
    /// triggering `op 20` or `Live::StreamEnded`, or `None` for any real
    /// stream deletion that must propagate normally.
    pub(super) fn take_reset_delete(&mut self, data: &Value) -> Option<Option<String>> {
        self.take_reset_delete_at(data, Instant::now())
    }

    fn take_reset_delete_at(&mut self, data: &Value, now: Instant) -> Option<Option<String>> {
        self.prune_expected_deletes(now);
        let key = data["stream_key"].as_str()?;
        if data["unavailable"].as_bool() == Some(true) {
            return None;
        }
        if !matches!(data["reason"].as_str(), None | Some("user_requested")) {
            return None;
        }
        let remove = match self.expected_deletes.get_mut(key) {
            Some((count, expires_at)) if *count > 0 && *expires_at > now => {
                *count -= 1;
                *count == 0
            }
            _ => return None,
        };
        if remove {
            self.expected_deletes.remove(key);
        }
        let watch_now = self
            .waiting
            .get_mut(key)
            .and_then(|pending| pending.send_watch_at.take().map(|_| key.to_owned()));
        if watch_now.is_some() {
            self.reschedule();
        }
        Some(watch_now)
    }

    fn prepare_end(&mut self, stream_key: &str) {
        if let Some(waiting) = self.waiting.remove(stream_key) {
            let _ = waiting
                .reply
                .send(Err(anyhow!("The stream was stopped before it started.")));
            self.reschedule();
        }
        self.expect_delete(stream_key, Instant::now());
    }

    /// Ends this account's stream, or stops watching someone else's.
    pub(super) async fn end(&mut self, gateway: &mut Gateway, stream_key: &str) -> Result<()> {
        self.prepare_end(stream_key);
        gateway.delete_stream(stream_key).await
    }

    /// Whether a stream server update is for a stream waiting here, rather
    /// than one moving a stream under way.
    pub(super) fn awaits(&self, data: &Value) -> bool {
        data["stream_key"]
            .as_str()
            .is_some_and(|key| self.waiting.contains_key(key))
    }

    /// Passes a stream dispatch to the streams being opened, and answers those
    /// that are now ready or that Discord refused.
    pub(super) fn apply(&mut self, tracker: &Tracker, event: &Dispatch) {
        let data = &event.data;
        let Some(key) = data["stream_key"].as_str() else {
            return;
        };
        let Some(mut waiting) = self.waiting.remove(key) else {
            return;
        };
        if event.event == Event::StreamDelete {
            let reason = match data["reason"].as_str() {
                Some("stream_full") => "The stream is full.",
                Some("unauthorized") => "You aren't allowed to stream or watch here.",
                _ => "The stream ended before it started.",
            };
            let _ = waiting.reply.send(Err(anyhow!(reason)));
            self.reschedule();
            return;
        }
        // Ignore stale pre-reset stream events until `op 20` has been sent.
        if waiting.send_watch_at.is_some() {
            self.waiting.insert(key.to_owned(), waiting);
            return;
        }
        waiting.opening.apply(key, &event.event, data);
        self.finish(tracker, key, waiting);
        self.reschedule();
    }

    /// Answers the streams whose server Discord already named once this
    /// account's voice session is known too, as when it arrives after them.
    pub(super) fn voice_changed(&mut self, tracker: &Tracker) {
        let keys: Vec<String> = self.waiting.keys().cloned().collect();
        for key in keys {
            if let Some(waiting) = self.waiting.remove(&key) {
                self.finish(tracker, &key, waiting);
            }
        }
        self.reschedule();
    }

    /// Answers a stream once its server and this account's voice session are
    /// known, or keeps it waiting.
    fn finish(&mut self, tracker: &Tracker, key: &str, waiting: PendingStream) {
        if waiting.send_watch_at.is_some() {
            self.waiting.insert(key.to_owned(), waiting);
            return;
        }
        let session = tracker.voice_session(&waiting.guild);
        let fallback_rtc = waiting
            .allow_rtc_fallback
            .then(|| tracker.stream_rtc_server(key))
            .flatten();
        match session.and_then(|session| {
            waiting
                .opening
                .server_with_fallback(key, &tracker.me, session, fallback_rtc)
        }) {
            Some(server) => {
                let _ = waiting.reply.send(Ok(server));
            }
            None => {
                self.waiting.insert(key.to_owned(), waiting);
            }
        }
    }

    /// Advances reset-watch delays and expires streams whose own per-stream
    /// deadline has elapsed, returning stream keys that now need `op 20`.
    pub(super) async fn next_due(&mut self) -> Vec<String> {
        self.next_deadline.as_mut().await;
        let now = Instant::now();
        self.prune_expected_deletes(now);
        let mut to_watch = Vec::new();
        for (key, pending) in &mut self.waiting {
            if pending.send_watch_at.is_some_and(|at| at <= now) {
                pending.send_watch_at = None;
                to_watch.push(key.clone());
            }
        }
        let expired: Vec<String> = self
            .waiting
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired {
            to_watch.retain(|k| k != &key);
            if let Some(waiting) = self.waiting.remove(&key) {
                let _ = waiting.reply.send(Err(anyhow!(
                    "Discord didn't assign a stream server. Try again."
                )));
            }
        }
        self.reschedule();
        to_watch
    }

    pub(super) fn fail(&mut self, message: &str) {
        self.expected_deletes.clear();
        for (_, waiting) in self.waiting.drain() {
            let _ = waiting.reply.send(Err(anyhow!("{message}")));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn a_stream_opens_when_the_voice_session_comes_last() {
        let ready = json!({
            "user": {"id": "1", "username": "me"},
            "guilds": [{"id": "10", "properties": {"name": "Test"}, "channels": [
                {"id": "11", "name": "Lounge", "type": 2, "position": 0},
            ]}],
        });
        let mut tracker = Tracker::from_ready("1".into(), &ready, Default::default());
        let mut openings = StreamOpenings::new();
        let (reply, mut answer) = oneshot::channel();
        let key = "guild:10:11:2";
        openings.wait(key.into(), "10".into(), reply, "replaced");
        for (event, data) in [
            (
                Event::StreamCreate,
                json!({"stream_key": key, "rtc_server_id": "99"}),
            ),
            (
                Event::StreamServerUpdate,
                json!({"stream_key": key, "token": "t", "endpoint": "e"}),
            ),
        ] {
            openings.apply(&tracker, &Dispatch { event, data });
        }
        assert!(answer.try_recv().is_err(), "no voice session yet");
        tracker.apply(
            &Event::VoiceStateUpdate,
            &json!({"guild_id": "10", "user_id": "1", "channel_id": "11", "session_id": "s"}),
        );
        openings.voice_changed(&tracker);
        let server = answer.try_recv().expect("answered").expect("opened");
        assert_eq!(
            (server.session_id.as_str(), server.rtc_server_id.as_str()),
            ("s", "99")
        );
        assert!(!openings.waiting());
    }

    #[tokio::test]
    async fn timing_out_one_stream_does_not_fail_other_pending_streams() {
        let ready = json!({
            "user": {"id": "1", "username": "me"},
            "guilds": [{"id": "10", "properties": {"name": "Test"}, "channels": [
                {"id": "11", "name": "Lounge", "type": 2, "position": 0},
            ]}],
        });
        let mut tracker = Tracker::from_ready("1".into(), &ready, Default::default());
        tracker.apply(
            &Event::VoiceStateUpdate,
            &json!({"guild_id": "10", "user_id": "1", "channel_id": "11", "session_id": "s"}),
        );

        let mut openings = StreamOpenings::new();
        let (reply_a, mut answer_a) = oneshot::channel();
        let (reply_b, mut answer_b) = oneshot::channel();
        let key_a = "guild:10:11:2";
        let key_b = "guild:10:11:3";

        openings.wait_with_timeout(
            key_a.into(),
            "10".into(),
            reply_a,
            "replaced",
            Duration::from_millis(40),
        );
        openings.wait_with_timeout(
            key_b.into(),
            "10".into(),
            reply_b,
            "replaced",
            Duration::from_secs(5),
        );

        assert!(openings.next_due().await.is_empty());

        assert!(
            answer_a.try_recv().expect("stream A timed out").is_err(),
            "expired stream A must fail"
        );
        assert!(
            answer_b.try_recv().is_err(),
            "non-expired stream B must remain pending"
        );
        assert!(openings.waiting());

        for (event, data) in [
            (
                Event::StreamCreate,
                json!({"stream_key": key_b, "rtc_server_id": "88"}),
            ),
            (
                Event::StreamServerUpdate,
                json!({"stream_key": key_b, "token": "tb", "endpoint": "eb"}),
            ),
        ] {
            openings.apply(&tracker, &Dispatch { event, data });
        }
        let server_b = answer_b
            .try_recv()
            .expect("stream B answered")
            .expect("stream B opened cleanly");
        assert_eq!(server_b.rtc_server_id, "88");
        assert!(!openings.waiting());
    }

    #[tokio::test]
    async fn rewatch_reset_consumes_expected_delete_and_uses_rtc_fallback() {
        let ready = json!({
            "user": {"id": "1", "username": "me"},
            "guilds": [{"id": "10", "properties": {"name": "Test"}, "channels": [
                {"id": "11", "name": "Lounge", "type": 2, "position": 0},
            ]}],
        });
        let mut tracker = Tracker::from_ready("1".into(), &ready, Default::default());
        tracker.apply(
            &Event::VoiceStateUpdate,
            &json!({"guild_id": "10", "user_id": "1", "channel_id": "11", "session_id": "s"}),
        );
        let key = "guild:10:11:2";
        tracker.apply(
            &Event::StreamCreate,
            &json!({"stream_key": key, "rtc_server_id": "old-rtc"}),
        );

        let mut openings = StreamOpenings::new();
        let (reply, mut answer) = oneshot::channel();
        openings.wait_for_reset(
            key.into(),
            "10".into(),
            reply,
            "replaced",
            Duration::from_secs(5),
            Duration::from_millis(200),
        );

        // Stale server update before `op 19` delete completes must not resolve early.
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamServerUpdate,
                data: json!({"stream_key": key, "token": "stale", "endpoint": "stale"}),
            },
        );
        assert!(answer.try_recv().is_err());

        // Expected `STREAM_DELETE` echo triggers immediate `op 20` watch.
        let delete_data =
            json!({"stream_key": key, "unavailable": false, "reason": "user_requested"});
        assert_eq!(
            openings.take_reset_delete(&delete_data),
            Some(Some(key.to_owned()))
        );
        tracker.apply(&Event::StreamDelete, &delete_data);

        // A second `user_requested` delete is NOT swallowed.
        assert_eq!(openings.take_reset_delete(&delete_data), None);

        // Fresh STREAM_CREATE + STREAM_SERVER_UPDATE resolve cleanly.
        for (event, data) in [
            (
                Event::StreamCreate,
                json!({"stream_key": key, "rtc_server_id": "new-rtc"}),
            ),
            (
                Event::StreamServerUpdate,
                json!({"stream_key": key, "token": "fresh-tok", "endpoint": "fresh-ep"}),
            ),
        ] {
            tracker.apply(&event, &data);
            openings.apply(&tracker, &Dispatch { event, data });
        }
        let server = answer.try_recv().expect("answered").expect("rewatched");
        assert_eq!(
            (
                server.rtc_server_id.as_str(),
                server.token.as_str(),
                server.endpoint.as_str(),
            ),
            ("new-rtc", "fresh-tok", "fresh-ep")
        );

        // If Discord skips STREAM_CREATE on a later open, tracker's rtc_server_id fallback suffices.
        let (reply2, mut answer2) = oneshot::channel();
        openings.wait_for_reset(
            key.into(),
            "10".into(),
            reply2,
            "replaced",
            Duration::from_secs(5),
            Duration::from_millis(30),
        );
        // No STREAM_DELETE echo arrives -> timer fires and emits `key` for `op 20`.
        assert_eq!(openings.next_due().await, vec![key.to_owned()]);
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamServerUpdate,
                data: json!({"stream_key": key, "token": "tok2", "endpoint": "ep2"}),
            },
        );
        let server2 = answer2.try_recv().expect("answered").expect("fallback rtc");
        assert_eq!(
            (server2.rtc_server_id.as_str(), server2.token.as_str()),
            ("new-rtc", "tok2")
        );
    }

    #[tokio::test]
    async fn late_reset_and_end_deletes_are_swallowed_without_killing_new_watch() {
        let ready = json!({
            "user": {"id": "1", "username": "me"},
            "guilds": [{"id": "10", "properties": {"name": "Test"}, "channels": [
                {"id": "11", "name": "Lounge", "type": 2, "position": 0},
            ]}],
        });
        let mut tracker = Tracker::from_ready("1".into(), &ready, Default::default());
        tracker.apply(
            &Event::VoiceStateUpdate,
            &json!({"guild_id": "10", "user_id": "1", "channel_id": "11", "session_id": "s"}),
        );
        let key = "guild:10:11:2";
        let delete_data =
            json!({"stream_key": key, "unavailable": false, "reason": "user_requested"});

        // Case 1: `op 19` echo arrives >300 ms later, AFTER `next_due` already emitted `op 20`
        // while `PendingStream` is still waiting.
        let mut openings = StreamOpenings::new();
        let (reply, mut answer) = oneshot::channel();
        openings.wait_for_reset(
            key.into(),
            "10".into(),
            reply,
            "replaced",
            OPEN_TIMEOUT,
            Duration::from_millis(30),
        );
        assert_eq!(openings.next_due().await, vec![key.to_owned()]);
        let after_reset_wait = Instant::now() + RESET_DELETE_WAIT + Duration::from_millis(150);
        // Unavailable or non-user_requested deletes are never swallowed.
        assert_eq!(
            openings.take_reset_delete_at(
                &json!({
                    "stream_key": key,
                    "unavailable": true,
                    "reason": "user_requested"
                }),
                after_reset_wait,
            ),
            None
        );
        assert_eq!(
            openings.take_reset_delete_at(
                &json!({
                    "stream_key": key,
                    "unavailable": false,
                    "reason": "stream_ended"
                }),
                after_reset_wait,
            ),
            None
        );
        // Late echo is swallowed as `Some(None)` and does not fail `PendingStream`.
        assert_eq!(
            openings.take_reset_delete_at(&delete_data, after_reset_wait),
            Some(None)
        );
        assert!(answer.try_recv().is_err());
        for (event, data) in [
            (
                Event::StreamCreate,
                json!({"stream_key": key, "rtc_server_id": "rtc-1"}),
            ),
            (
                Event::StreamServerUpdate,
                json!({"stream_key": key, "token": "tok-1", "endpoint": "ep-1"}),
            ),
        ] {
            tracker.apply(&event, &data);
            openings.apply(&tracker, &Dispatch { event, data });
        }
        let server = answer.try_recv().expect("answered").expect("opened");
        assert_eq!(server.token, "tok-1");

        // Case 2: `op 19` echo arrives >300 ms later, AFTER `PendingStream` ALREADY opened
        // and left `self.waiting`.
        let (reply2, mut answer2) = oneshot::channel();
        openings.wait_for_reset(
            key.into(),
            "10".into(),
            reply2,
            "replaced",
            OPEN_TIMEOUT,
            Duration::from_millis(30),
        );
        assert_eq!(openings.next_due().await, vec![key.to_owned()]);
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamServerUpdate,
                data: json!({"stream_key": key, "token": "tok-2", "endpoint": "ep-2"}),
            },
        );
        let server2 = answer2.try_recv().expect("answered").expect("opened");
        assert_eq!(server2.token, "tok-2");
        assert!(!openings.waiting());
        let after_open = Instant::now() + Duration::from_millis(500);
        assert_eq!(
            openings.take_reset_delete_at(&delete_data, after_open),
            Some(None)
        );
        // A second delete without a matching `op 19` propagates normally.
        assert_eq!(
            openings.take_reset_delete_at(&delete_data, after_open),
            None
        );

        // Case 3: Echo from `end()` is swallowed even if a new watch starts right away.
        openings.prepare_end(key);
        let (reply3, mut answer3) = oneshot::channel();
        openings.wait(key.into(), "10".into(), reply3, "replaced");
        assert_eq!(openings.take_reset_delete(&delete_data), Some(None));
        assert!(answer3.try_recv().is_err());
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamServerUpdate,
                data: json!({"stream_key": key, "token": "tok-3", "endpoint": "ep-3"}),
            },
        );
        assert_eq!(answer3.try_recv().unwrap().unwrap().token, "tok-3");

        // Case 4: Expected delete expires after `EXPECTED_DELETE_TTL` (3 s).
        openings.prepare_end(key);
        let expired_at = Instant::now() + EXPECTED_DELETE_TTL + Duration::from_millis(10);
        assert_eq!(
            openings.take_reset_delete_at(&delete_data, expired_at),
            None
        );
    }

    #[tokio::test]
    async fn go_live_waits_for_fresh_stream_create_instead_of_stale_rtc_fallback() {
        let ready = json!({
            "user": {"id": "1", "username": "me"},
            "guilds": [{"id": "10", "properties": {"name": "Test"}, "channels": [
                {"id": "11", "name": "Lounge", "type": 2, "position": 0},
            ]}],
        });
        let mut tracker = Tracker::from_ready("1".into(), &ready, Default::default());
        tracker.apply(
            &Event::VoiceStateUpdate,
            &json!({"guild_id": "10", "user_id": "1", "channel_id": "11", "session_id": "s"}),
        );
        let key = "guild:10:11:1";
        tracker.apply(
            &Event::StreamCreate,
            &json!({"stream_key": key, "rtc_server_id": "stale-rtc"}),
        );
        let mut openings = StreamOpenings::new();
        let (reply, mut answer) = oneshot::channel();
        openings.wait_with_options(
            key.into(),
            "10".into(),
            reply,
            "replaced",
            OPEN_TIMEOUT,
            false,
        );
        // STREAM_SERVER_UPDATE arriving before STREAM_CREATE must NOT pair with stale-rtc.
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamServerUpdate,
                data: json!({"stream_key": key, "token": "new-tok", "endpoint": "new-ep"}),
            },
        );
        assert!(
            answer.try_recv().is_err(),
            "go_live must wait for fresh STREAM_CREATE"
        );
        openings.apply(
            &tracker,
            &Dispatch {
                event: Event::StreamCreate,
                data: json!({"stream_key": key, "rtc_server_id": "fresh-rtc"}),
            },
        );
        let server = answer.try_recv().unwrap().unwrap();
        assert_eq!(server.rtc_server_id, "fresh-rtc");
        assert_eq!(server.token, "new-tok");
    }
}
