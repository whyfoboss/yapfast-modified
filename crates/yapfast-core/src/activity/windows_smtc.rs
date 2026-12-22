//! Real Windows System Media Transport Controls (SMTC) integration
//! via the Windows Runtime (WinRT) `Windows.Media.Control` APIs.
//!
//! Provides event-driven media session tracking for desktop music players
//! (Spotify, SoundCloud, Apple Music) and browsers (Chrome, Edge).

use super::{MediaTrack, RepeatMode};

/// Playback transport command dispatched to the active Windows SMTC media session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtcCommand {
    TogglePlayPause,
    Next,
    Previous,
    SeekMs(u64),
    Seek {
        generation: u64,
        id: u64,
        position_ms: u64,
    },
    SetShuffle(bool),
    SetRepeat(RepeatMode),
}

#[cfg(windows)]
fn clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Formats a media timestamp in milliseconds as `m:ss` (or `h:mm:ss`).
pub fn format_media_time(ms: u64) -> String {
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs / 60) % 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

/// Converts a normalized `0.0..=1.0` seek ratio into milliseconds within `duration_ms`.
pub fn seek_position_ms(duration_ms: u64, ratio: f32) -> Option<u64> {
    if duration_ms == 0 || !ratio.is_finite() {
        return None;
    }
    let ratio = f64::from(ratio.clamp(0.0, 1.0));
    Some(
        ((duration_ms as f64) * ratio)
            .round()
            .clamp(0.0, duration_ms as f64) as u64,
    )
}

/// The last authoritative clock is independent of the optimistic UI clock.
/// Superseding a seek must not turn its preview into a fallback sample.
#[derive(Clone, Copy)]
pub struct PendingMediaSeek {
    pub id: u64,
    pub target: u64,
    fallback: (u64, Option<u64>),
}

impl PendingMediaSeek {
    pub fn new(id: u64, target: u64, track: &MediaTrack, previous: Option<Self>) -> Self {
        Self {
            id,
            target,
            fallback: previous.map_or((track.position_ms, track.position_updated_ms), |s| {
                s.fallback
            }),
        }
    }

    pub fn restore(self, track: &mut MediaTrack) {
        (track.position_ms, track.position_updated_ms) = self.fallback;
    }

    /// Compare the clocks at the same instant, not a moving sample against the
    /// original stationary target. A late pause freezes the optimistic clock too.
    pub fn reconcile(
        &mut self,
        old: &MediaTrack,
        sample: &mut MediaTrack,
        now: u64,
        delivered: bool,
    ) -> bool {
        let projected = |t: &MediaTrack| {
            let elapsed = if t.is_playing {
                now.saturating_sub(t.position_updated_ms.unwrap_or(now))
            } else {
                0
            };
            t.position_ms
                .saturating_add(elapsed)
                .min(t.duration_ms.max(t.position_ms))
        };
        if sample.observation.seek_result == Some((self.id, false)) {
            return true;
        }
        let expected = projected(old);
        let actual = projected(sample);
        // Before the coalescing timer delivers this id, a nearby echo belongs
        // to a previous command and cannot confirm the final drag position.
        if delivered
            && (expected.abs_diff(actual) <= 650 || self.target.abs_diff(sample.position_ms) <= 650)
        {
            return true;
        }
        if sample.position_updated_ms.is_none() || sample.position_updated_ms >= self.fallback.1 {
            self.fallback = (sample.position_ms, sample.position_updated_ms.or(Some(now)));
        }
        (sample.position_ms, sample.position_updated_ms) = if old.is_playing == sample.is_playing {
            (old.position_ms, old.position_updated_ms)
        } else {
            (expected, Some(now))
        };
        false
    }
}

/// Privacy-safe summary of SMTC session discovery (never contains track metadata or paths).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SmtcDiagnostic {
    #[default]
    NoSessions,
    AllInactiveOrVideo,
    UntrustedSource {
        kind: &'static str,
    },
    Selected {
        source: String,
    },
}

/// Normalizes short persisted preference keys, display names, and known aliases
/// to canonical player names used by `clean_source_name` and `is_trusted_music_source`.
pub fn normalize_preferred_player(raw: &str) -> Option<&'static str> {
    let cleaned = raw.replace('\u{00A0}', " ");
    let lower = cleaned.trim().to_lowercase();
    match lower.as_str() {
        "" | "auto" => None,
        "soundcloud" | "soundcloud-rs" | "soundcloud-desktop" | "soundcloud-native"
        | "soundcloud native" | "soundcloud desktop" => Some("SoundCloud"),
        "spotify" => Some("Spotify"),
        "apple" | "apple music" | "applemusic" | "apple-music" => Some("Apple Music"),
        "youtube" | "youtube music" | "youtubemusic" | "youtube-music" | "youtube_music" => {
            Some("YouTube Music")
        }
        "yandex"
        | "yandex music"
        | "yandexmusic"
        | "yandex-music"
        | "yandex_music"
        | "yandex.music"
        | "яндекс"
        | "яндекс музыка"
        | "яндекс.музыка" => Some("Yandex Music"),
        "tidal" => Some("TIDAL"),
        "deezer" => Some("Deezer"),
        "cider" => Some("Cider"),
        "vk" | "vk music" | "vkmusic" | "vk-music" | "vk.music" | "вк музыка" => {
            Some("VK Music")
        }
        "musicbee" => Some("MusicBee"),
        "aimp" => Some("AIMP"),
        "foobar2000" => Some("foobar2000"),
        _ => None,
    }
}

#[cfg(windows)]
type GuardedCommandQueue =
    std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(Option<u64>, SmtcCommand)>>>;

/// Bounded non-blocking handle for sending playback commands to the SMTC worker thread.
#[derive(Clone, Debug)]
pub struct SmtcController {
    sender: std::sync::mpsc::SyncSender<SmtcCommand>,
    preferred_player: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    session_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    diagnostic: std::sync::Arc<std::sync::Mutex<SmtcDiagnostic>>,
    #[cfg(windows)]
    guarded_queue: Option<GuardedCommandQueue>,
    #[cfg(windows)]
    wake: Option<winrt::CommandWake>,
}

impl SmtcController {
    const MAX_QUEUE: usize = 16;

    /// Creates an unbound controller + receiver pair (used for deterministic tests).
    pub fn channel() -> (Self, std::sync::mpsc::Receiver<SmtcCommand>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(Self::MAX_QUEUE);
        (
            Self {
                sender,
                preferred_player: std::sync::Arc::new(std::sync::Mutex::new(None)),
                session_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                diagnostic: std::sync::Arc::new(std::sync::Mutex::new(SmtcDiagnostic::NoSessions)),
                #[cfg(windows)]
                guarded_queue: None,
                #[cfg(windows)]
                wake: None,
            },
            receiver,
        )
    }

    /// Queues `command` and wakes the Windows SMTC thread when running.
    pub fn send(&self, command: SmtcCommand) -> bool {
        self.send_for_session(0, command)
    }

    #[cfg(test)]
    pub fn set_session_gen(&self, value: u64) {
        use std::sync::atomic::Ordering;
        self.session_gen.store(value, Ordering::Release);
    }

    /// Queues `command` only if the active SMTC session still matches `expected_gen`
    /// (`0` skips the generation check for unbound test channels).
    pub fn send_for_session(&self, expected_gen: u64, command: SmtcCommand) -> bool {
        use std::sync::atomic::Ordering;
        if expected_gen != 0 && self.session_gen.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        #[cfg(windows)]
        if let Some(queue) = self.guarded_queue.as_ref() {
            let sent = if let Ok(mut guard) = queue.lock() {
                if guard.len() >= Self::MAX_QUEUE {
                    false
                } else {
                    guard.push_back(((expected_gen != 0).then_some(expected_gen), command));
                    true
                }
            } else {
                false
            };
            if sent && let Some(wake) = &self.wake {
                wake.wake();
            }
            return sent;
        }
        let sent = self.sender.try_send(command).is_ok();
        #[cfg(windows)]
        if sent && let Some(wake) = &self.wake {
            wake.wake();
        }
        sent
    }

    /// Returns the latest privacy-safe SMTC discovery diagnostic state.
    pub fn diagnostic(&self) -> SmtcDiagnostic {
        self.diagnostic
            .lock()
            .map(|d| d.clone())
            .unwrap_or_default()
    }

    /// Updates the preferred music player (`None` or `"auto"` restores automatic ranking)
    /// and wakes the SMTC session picker immediately.
    pub fn set_preferred_player(&self, player: Option<String>) {
        let normalized = player
            .as_deref()
            .and_then(normalize_preferred_player)
            .map(str::to_owned);
        if let Ok(mut guard) = self.preferred_player.lock() {
            if *guard == normalized {
                return;
            }
            *guard = normalized;
        }
        #[cfg(windows)]
        if let Some(wake) = &self.wake {
            wake.wake_session();
        }
    }
}

/// Resolves executable identities and Store package families. A browser page title
/// or a music service mentioned in an unrelated path is not an application ID.
pub fn clean_source_name(raw_id: &str) -> String {
    let basename = raw_id.rsplit(['\\', '/']).next().unwrap_or_default().trim();
    let normalized = basename.replace('\u{00A0}', " ");
    let lower = normalized.trim().to_lowercase();
    let app = lower.strip_suffix(".exe").unwrap_or(&lower);
    let package = app
        .split_once('!')
        .and_then(|(family, _)| family.rsplit_once('_'));
    let candidate = package.map_or_else(
        || app.split_once('!').map_or(app, |(head, _)| head),
        |(name, _)| name,
    );
    let candidate = candidate.strip_suffix(".exe").unwrap_or(candidate);
    let name = match candidate {
        "spotify" | "spotifyab.spotifymusic" => "Spotify",
        "soundcloud"
        | "soundcloud-rs"
        | "soundcloud-desktop"
        | "soundcloud-native"
        | "soundcloud-native-ui"
        | "soundcloudnative"
        | "soundcloudnative.desktop.app"
        | "com.richardhbtz.soundcloud-rpc" => "SoundCloud",
        "apple music" | "applemusic" | "apple-music" | "appleinc.applemusicwin" => "Apple Music",
        "cider" | "cidercollective.cider" | "sh.cider.electron" => "Cider",
        "tidal" | "tidalmusicas.tidal" | "tidal-hifi" => "TIDAL",
        "deezer" | "deezermusic" | "deezer-desktop" | "deezer.62021768415af" => "Deezer",
        "yandex music"
        | "yandexmusic"
        | "yandex-music"
        | "yandex_music"
        | "yandex.music"
        | "yandexllc.yandexmusic"
        | "ru.yandex.desktop.music"
        | "ru.yandex.music"
        | "a025c540.yandex.music"
        | "яндекс музыка"
        | "яндекс.музыка" => "Yandex Music",
        "youtube music"
        | "youtube-music"
        | "youtubemusic"
        | "youtube_music"
        | "com.github.th-ch.youtube-music"
        | "ytmdesktop"
        | "youtube-music-desktop-app" => "YouTube Music",
        "vk music" | "vkmusic" | "vk-music" | "vk.music" | "вк музыка" => "VK Music",
        "foobar2000" => "foobar2000",
        "musicbee" => "MusicBee",
        "aimp" | "aimp3" | "aimp4" | "aimp5" => "AIMP",
        "msedgewebview2" | "webview2" => "WebView2",
        "msedge" | "edge" => "Edge",
        "firefox" | "308046b0af4a39cb" => "Firefox",
        "chrome" | "google chrome" | "chromium" => "Chrome",
        "brave" => "Brave",
        "opera" => "Opera",
        "vivaldi" => "Vivaldi",
        "arc" => "Arc",
        "vlc" | "videolan.vlc" => "VLC",
        _ if app.is_empty()
            || app.contains(['!', '{', '}'])
            || (app.len() >= 12 && app.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')) =>
        {
            "Media"
        }
        _ if lower.ends_with(".exe") => &basename[..basename.len().saturating_sub(4)],
        _ => basename,
    };
    name.to_owned()
}

/// State tracking for active media sessions, supporting deterministic event processing and testing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaSessionState {
    pub playback_type: PlaybackType,
    pub source_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_playing: bool,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub can_play_pause: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub can_seek: bool,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub position_updated_ms: Option<u64>,
    pub has_session: bool,
    pub thumbnail: Option<std::sync::Arc<crate::chat::Picture>>,
}

impl Default for MediaSessionState {
    fn default() -> Self {
        Self {
            playback_type: PlaybackType::Unknown,
            source_id: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            is_playing: false,
            shuffle: false,
            repeat_mode: RepeatMode::Off,
            can_play_pause: true,
            can_play: true,
            can_pause: true,
            can_previous: true,
            can_next: true,
            can_seek: true,
            can_shuffle: false,
            can_repeat: false,
            duration_ms: 0,
            position_ms: 0,
            position_updated_ms: None,
            has_session: false,
            thumbnail: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackType {
    #[default]
    Unknown,
    Music,
    Video,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimelineSample {
    revision: Option<u64>,
    duration: u64,
    position: u64,
}

#[cfg(any(windows, test))]
impl TimelineSample {
    fn new(revision: Option<u64>, start: u64, end: u64, position: u64) -> Self {
        let duration = end.saturating_sub(start);
        let position = position.saturating_sub(start);
        Self {
            revision,
            duration,
            position: if duration == 0 {
                position
            } else {
                position.min(duration)
            },
        }
    }

    // A late event from an earlier seek must not rewind an already confirmed
    // clock. Some players reuse a timestamp even on seeks; accept equal stamps.
    fn supersedes(self, previous: Option<Self>, now: u64) -> bool {
        previous.is_none_or(|old| {
            old != self
                && !matches!((old.revision, self.revision),
            (Some(a), Some(b)) if b < a && a <= now.saturating_add(1_000))
        })
    }

    #[cfg(test)]
    fn belongs_to_next_track(self, previous: Self) -> bool {
        self.belongs_to_next_track_after(previous, None)
    }

    fn belongs_to_next_track_after(self, previous: Self, track_changed_at_ms: Option<u64>) -> bool {
        if self.duration == 0 || self.position >= self.duration {
            return false;
        }
        // WebView2 keeps `position` near 0ms with the track's start `LastUpdatedTime`
        // for the entire duration of playback. Reject the old track's stale sample even
        // when `position <= 1_000` if its revision predates `track_changed_at_ms`.
        if let (Some(rev), Some(changed_at)) = (self.revision, track_changed_at_ms)
            && changed_at.saturating_sub(rev) > 2_500
            && (self == previous
                || (self.duration == previous.duration
                    && previous.revision.is_some_and(|prev| rev <= prev)))
        {
            return false;
        }
        if self.position <= 1_000
            || self.duration != previous.duration
            || previous.position.saturating_sub(self.position) >= 1_000
        {
            return true;
        }
        if let (Some(next_rev), Some(prev_rev)) = (self.revision, previous.revision)
            && next_rev > prev_rev
        {
            let rev_after_change = track_changed_at_ms.is_some_and(|at| next_rev >= at);
            let projected = previous.position.saturating_add(next_rev - prev_rev);
            let jumped = self.position.abs_diff(projected) >= 1_000;
            return rev_after_change || jumped;
        }
        false
    }

    /// Resolves the UTC millisecond anchor (`position_updated_ms`) for this sample.
    ///
    /// Preserves WinRT `LastUpdatedTime` when attaching to an already-playing track
    /// (such as WebView2/SoundCloud, which only reports `Position ≈ 0` at track start
    /// without periodic updates), while guarding against stale revisions from a
    /// previous track or out-of-range timestamps.
    fn resolve_updated_ms(self, previous: Option<Self>, had_stale_track: bool, now_ms: u64) -> u64 {
        const FUTURE_SKEW_MS: u64 = 1_000;
        const STALE_SLACK_MS: u64 = 5_000;
        const UNKNOWN_DURATION_MAX_AGE_MS: u64 = 300_000;

        let Some(stamp) = self.revision else {
            return now_ms;
        };
        if stamp > now_ms.saturating_add(FUTURE_SKEW_MS) {
            return now_ms;
        }
        let clamped_stamp = stamp.min(now_ms);
        let age = now_ms.saturating_sub(clamped_stamp);

        if had_stale_track {
            let newer_than_prev = previous
                .and_then(|old| old.revision)
                .is_none_or(|old| stamp > old);
            if !newer_than_prev && age > 2_500 {
                return now_ms;
            }
        } else if let Some(old_rev) = previous.and_then(|old| old.revision)
            && stamp <= old_rev
        {
            return now_ms;
        }

        let max_age = if self.duration > 0 {
            self.duration
                .saturating_sub(self.position)
                .saturating_add(STALE_SLACK_MS)
        } else {
            UNKNOWN_DURATION_MAX_AGE_MS
        };
        if age > max_age {
            return now_ms;
        }
        clamped_stamp
    }
}

impl MediaSessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles a new active media session or session switch.
    pub fn on_session_changed(&mut self, source_id: String) {
        self.source_id = source_id;
        self.has_session = true;
    }

    /// Handles session closing or termination.
    pub fn on_session_closed(&mut self) {
        self.has_session = false;
        self.is_playing = false;
        self.shuffle = false;
        self.repeat_mode = RepeatMode::Off;
        self.can_play_pause = true;
        self.can_play = true;
        self.can_pause = true;
        self.can_previous = true;
        self.can_next = true;
        self.can_seek = true;
        self.can_shuffle = false;
        self.can_repeat = false;
        self.title.clear();
        self.artist.clear();
        self.album.clear();
        self.duration_ms = 0;
        self.position_ms = 0;
        self.position_updated_ms = None;
        self.thumbnail = None;
        self.playback_type = PlaybackType::Unknown;
    }

    /// Updates track metadata (title, artist, album).
    pub fn on_media_properties_changed(&mut self, title: String, artist: String, album: String) {
        self.title = title.trim().to_string();
        self.artist = artist.trim().to_string();
        self.album = album.trim().to_string();
    }

    /// Updates playback state (Playing vs Paused/Stopped).
    pub fn on_playback_info_changed(&mut self, is_playing: bool) {
        self.is_playing = is_playing;
    }

    /// Updates track timeline (duration and playback position in milliseconds).
    pub fn on_timeline_changed(&mut self, duration_ms: u64, position_ms: u64) {
        self.duration_ms = duration_ms;
        self.position_ms = if duration_ms == 0 {
            position_ms
        } else {
            position_ms.min(duration_ms)
        };
    }

    /// Freezes the extrapolated playback position when transitioning from playing
    /// to paused before a fresh SMTC timeline sample arrives.
    pub fn freeze_playing_position(&mut self, now_ms: u64) {
        let Some(updated) = self.position_updated_ms else {
            return;
        };
        let next = self
            .position_ms
            .saturating_add(now_ms.saturating_sub(updated));
        self.position_ms = if self.duration_ms == 0 {
            next
        } else {
            next.min(self.duration_ms)
        };
        self.position_updated_ms = Some(now_ms);
    }

    /// Converts current state into an optional `MediaTrack`.
    ///
    /// Returns `None` if no session is active, no title is reported, or
    /// playback is completely stopped.
    pub fn to_media_track(&self) -> Option<MediaTrack> {
        if !self.has_session || self.title.is_empty() || self.playback_type == PlaybackType::Video {
            return None;
        }

        let source = clean_source_name(&self.source_id);
        let trusted_music_source = is_trusted_music_source(&source);
        Some(MediaTrack {
            observation: Default::default(),
            requires_music_rpc: !trusted_music_source,
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_ms: self.duration_ms,
            position_ms: self.position_ms,
            position_updated_ms: self.position_updated_ms,
            is_playing: self.is_playing,
            shuffle: self.shuffle,
            repeat_mode: self.repeat_mode,
            can_play_pause: self.can_play_pause,
            can_play: self.can_play,
            can_pause: self.can_pause,
            can_previous: self.can_previous,
            can_next: self.can_next,
            can_seek: self.can_seek,
            can_shuffle: self.can_shuffle,
            can_repeat: self.can_repeat,
            thumbnail_url: None,
            thumbnail: self.thumbnail.clone(),
            url: None,
            source: Some(source),
        })
    }
}

pub fn is_trusted_music_source(source: &str) -> bool {
    matches!(
        source,
        "SoundCloud"
            | "Spotify"
            | "Apple Music"
            | "Cider"
            | "TIDAL"
            | "Deezer"
            | "Yandex Music"
            | "YouTube Music"
            | "VK Music"
            | "foobar2000"
            | "MusicBee"
            | "AIMP"
    )
}

#[cfg(any(windows, test))]
pub(crate) fn is_soundcloud_family(id: &str) -> bool {
    matches!(clean_source_name(id).as_str(), "SoundCloud" | "WebView2")
}

#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionCandidate {
    pub raw_id: String,
    pub active: bool,
    pub playback_type: PlaybackType,
    pub reported: bool,
    pub from_webview: bool,
}

#[cfg(any(windows, test))]
impl SessionCandidate {
    pub(crate) fn is_webview(&self) -> bool {
        self.from_webview || clean_source_name(&self.raw_id) == "WebView2"
    }
}

/// Picks the preferred SMTC session index from `GetSessions()`.
/// Keeps SoundCloud and embedded WebView2 music players (such as Tauri `soundcloud-rs`)
/// Stable playback track identity across metadata refreshes, including player family,
/// title, artist, and album (avoiding title-only collisions).
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TrackIdentity {
    pub source_family: String,
    pub title: String,
    pub artist: String,
    pub album: String,
}

#[cfg(any(windows, test))]
impl TrackIdentity {
    pub(crate) fn from_fields(source_id: &str, title: &str, artist: &str, album: &str) -> Self {
        let cleaned = clean_source_name(source_id);
        let source_family = if matches!(cleaned.as_str(), "SoundCloud" | "WebView2") {
            "SoundCloud".to_owned()
        } else {
            cleaned
        };
        Self {
            source_family,
            title: title.trim().to_owned(),
            artist: artist.trim().to_owned(),
            album: album.trim().to_owned(),
        }
    }
}

/// Fast deterministic 64-bit FNV-1a fingerprint over raw SMTC thumbnail bytes.
#[cfg(any(windows, test))]
pub(crate) fn artwork_bytes_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= bytes.len() as u64;
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    hash
}

/// Byte-bounded LRU cache for recently decoded SMTC thumbnails so revisiting or
/// repeating a track applies local artwork immediately without redundant decoding.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct ArtworkCache {
    entries: std::collections::VecDeque<(
        TrackIdentity,
        u64,
        std::sync::Arc<crate::chat::Picture>,
        usize,
    )>,
    total_bytes: usize,
}

#[cfg(any(windows, test))]
impl ArtworkCache {
    const MAX_ENTRIES: usize = 16;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = 1024 * 1024;

    fn picture_bytes(pic: &crate::chat::Picture) -> usize {
        (pic.width as usize)
            .saturating_mul(pic.height as usize)
            .saturating_mul(4)
            .max(pic.rgba.len())
    }

    pub(crate) fn get_with_hash(
        &mut self,
        key: &TrackIdentity,
    ) -> Option<(u64, std::sync::Arc<crate::chat::Picture>)> {
        let pos = self.entries.iter().position(|(k, _, _, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let hash = entry.1;
        let pic = std::sync::Arc::clone(&entry.2);
        self.entries.push_back(entry);
        Some((hash, pic))
    }

    #[cfg(test)]
    pub(crate) fn get(
        &mut self,
        key: &TrackIdentity,
    ) -> Option<std::sync::Arc<crate::chat::Picture>> {
        self.get_with_hash(key).map(|(_, pic)| pic)
    }

    pub(crate) fn insert_with_hash(
        &mut self,
        key: TrackIdentity,
        hash: u64,
        pic: std::sync::Arc<crate::chat::Picture>,
    ) {
        let bytes = Self::picture_bytes(&pic);
        if bytes == 0 || bytes > Self::MAX_ENTRY_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|(k, _, _, _)| k == &key)
            && let Some((_, _, _, old_bytes)) = self.entries.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        }
        self.entries.push_back((key, hash, pic, bytes));
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        while self.entries.len() > Self::MAX_ENTRIES || self.total_bytes > Self::MAX_BYTES {
            if let Some((_, _, _, evicted)) = self.entries.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted);
            } else {
                break;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, key: TrackIdentity, pic: std::sync::Arc<crate::chat::Picture>) {
        let hash = artwork_bytes_hash(&pic.rgba);
        self.insert_with_hash(key, hash, pic);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

#[cfg(any(windows, test))]
#[derive(Debug)]
pub(crate) enum ThumbnailLoad {
    Missing,
    Unchanged(u64),
    Decoded {
        hash: u64,
        picture: crate::chat::Picture,
    },
}

#[cfg(any(windows, test))]
#[derive(Debug)]
pub(crate) enum ArtworkOutcome {
    Updated(std::sync::Arc<crate::chat::Picture>),
    RetryAfter(std::time::Duration),
    NoChange,
}

/// Tracks SMTC thumbnail fingerprints across track transitions so two-phase
/// updates (e.g. WebView2/Chromium updating title/artist before downloading the
/// new cover) never lock onto the previous track's cover or poison `ArtworkCache`.
#[cfg(any(windows, test))]
#[derive(Default)]
pub(crate) struct ArtworkTracker {
    current_hash: Option<u64>,
    last_smtc_hash: Option<u64>,
    prev_smtc: Option<(u64, String)>,
    prev_displayed: Option<(u64, String)>,
    deferred_same: Option<(u64, std::sync::Arc<crate::chat::Picture>)>,
    retries: u8,
}

#[cfg(any(windows, test))]
impl ArtworkTracker {
    const FIRST_RETRY: std::time::Duration = std::time::Duration::from_millis(250);
    const SECOND_RETRY: std::time::Duration = std::time::Duration::from_millis(700);

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn skip_decode_hash(&self) -> Option<u64> {
        self.current_hash
            .or_else(|| self.deferred_same.as_ref().map(|(hash, _)| *hash))
    }

    pub(crate) fn on_track_changed(
        &mut self,
        previous: Option<&TrackIdentity>,
        next: &TrackIdentity,
        cache: &mut ArtworkCache,
    ) -> Option<std::sync::Arc<crate::chat::Picture>> {
        let prev_displayed_hash = self.current_hash.take();
        self.deferred_same = None;
        self.retries = 0;

        if let Some(prev) = previous {
            let smtc_hash = self.last_smtc_hash.or(prev_displayed_hash);
            self.prev_smtc = smtc_hash.map(|hash| {
                let album = if prev_displayed_hash == Some(hash) {
                    prev.album.clone()
                } else if let Some((existing_hash, existing_album)) = &self.prev_smtc
                    && *existing_hash == hash
                {
                    existing_album.clone()
                } else {
                    prev.album.clone()
                };
                (hash, album)
            });
            self.prev_displayed = prev_displayed_hash.map(|hash| (hash, prev.album.clone()));
        } else {
            self.prev_smtc = None;
            self.prev_displayed = None;
        }

        if let Some((hash, pic)) = cache.get_with_hash(next) {
            self.current_hash = Some(hash);
            Some(pic)
        } else {
            None
        }
    }

    fn next_retry_delay(&mut self) -> Option<std::time::Duration> {
        if self.retries < 2 {
            self.retries += 1;
            Some(if self.retries == 1 {
                Self::FIRST_RETRY
            } else {
                Self::SECOND_RETRY
            })
        } else {
            self.retries = 3;
            None
        }
    }

    pub(crate) fn on_loaded(
        &mut self,
        identity: &TrackIdentity,
        from_retry: bool,
        retry_already_armed: bool,
        load: ThumbnailLoad,
        cache: &mut ArtworkCache,
    ) -> ArtworkOutcome {
        match load {
            ThumbnailLoad::Missing => {
                self.deferred_same = None;
                if self.current_hash.is_some() {
                    return ArtworkOutcome::NoChange;
                }
                if from_retry || !retry_already_armed {
                    self.next_retry_delay()
                        .map_or(ArtworkOutcome::NoChange, ArtworkOutcome::RetryAfter)
                } else {
                    ArtworkOutcome::NoChange
                }
            }
            ThumbnailLoad::Unchanged(hash) => {
                self.last_smtc_hash = Some(hash);
                if self.current_hash == Some(hash) {
                    return ArtworkOutcome::NoChange;
                }
                if self.deferred_same.as_ref().is_some_and(|(h, _)| *h == hash)
                    && (from_retry || !retry_already_armed)
                {
                    if let Some(delay) = self.next_retry_delay() {
                        return ArtworkOutcome::RetryAfter(delay);
                    }
                    if let Some((h, pic)) = self.deferred_same.take() {
                        self.current_hash = Some(h);
                        return ArtworkOutcome::Updated(pic);
                    }
                }
                ArtworkOutcome::NoChange
            }
            ThumbnailLoad::Decoded { hash, picture } => {
                self.last_smtc_hash = Some(hash);
                let stale_smtc = self
                    .prev_smtc
                    .as_ref()
                    .is_some_and(|(prev_hash, _)| *prev_hash == hash);
                let stale_displayed = self
                    .prev_displayed
                    .as_ref()
                    .is_some_and(|(prev_hash, _)| *prev_hash == hash);
                let stale_prev = stale_smtc || stale_displayed;
                if stale_prev && self.current_hash.is_some() {
                    return ArtworkOutcome::NoChange;
                }
                let same_album = !identity.album.is_empty()
                    && ((stale_smtc
                        && self
                            .prev_smtc
                            .as_ref()
                            .is_some_and(|(_, album)| album == &identity.album))
                        || (stale_displayed
                            && self
                                .prev_displayed
                                .as_ref()
                                .is_some_and(|(_, album)| album == &identity.album)));
                let arc = std::sync::Arc::new(picture);
                if stale_prev && !same_album {
                    self.deferred_same = Some((hash, arc));
                    if from_retry || !retry_already_armed {
                        if let Some(delay) = self.next_retry_delay() {
                            return ArtworkOutcome::RetryAfter(delay);
                        }
                        if let Some((h, pic)) = self.deferred_same.take() {
                            self.current_hash = Some(h);
                            return ArtworkOutcome::Updated(pic);
                        }
                    }
                    return ArtworkOutcome::NoChange;
                }
                self.deferred_same = None;
                self.current_hash = Some(hash);
                self.retries = 0;
                cache.insert_with_hash(identity.clone(), hash, std::sync::Arc::clone(&arc));
                ArtworkOutcome::Updated(arc)
            }
        }
    }
}

/// selected across pauses even when Windows promotes a background browser tab to `CurrentSession`.
#[cfg(test)]
pub(crate) fn pick_preferred_session(candidates: &[SessionCandidate]) -> Option<usize> {
    pick_preferred_session_with_pref(candidates, None)
}

#[cfg(any(windows, test))]
pub(crate) fn pick_preferred_session_with_pref(
    candidates: &[SessionCandidate],
    preferred_player: Option<&str>,
) -> Option<usize> {
    let pref = preferred_player.and_then(normalize_preferred_player);
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.active && c.playback_type != PlaybackType::Video)
        .max_by_key(|(idx, c)| {
            let source = clean_source_name(&c.raw_id);
            let is_webview = c.is_webview();
            let shadowed_by_direct = is_webview
                && candidates.iter().any(|other| {
                    other.active
                        && other.playback_type != PlaybackType::Video
                        && !other.is_webview()
                        && clean_source_name(&other.raw_id).eq_ignore_ascii_case(&source)
                });
            let matches_pref_exact = pref.is_some_and(|p| source.eq_ignore_ascii_case(p));
            let matches_pref_webview =
                pref.is_some_and(|p| p.eq_ignore_ascii_case("SoundCloud") && source == "WebView2");
            // User-preferred active player outranks auto; direct native sessions beat
            // WebView2 fallbacks for the same source (e.g. `soundcloud-native` vs `sc-drm-worker`).
            let rank = if matches_pref_exact {
                4
            } else if matches_pref_webview {
                3
            } else if is_trusted_music_source(&source) {
                2
            } else if source == "WebView2" {
                1
            } else {
                0
            };
            (
                rank,
                !shadowed_by_direct,
                c.reported,
                std::cmp::Reverse(*idx),
            )
        })
        .map(|(idx, _)| idx)
}

#[cfg(any(windows, test))]
pub(crate) fn apply_webview_host_resolution(
    candidates: &mut [SessionCandidate],
    idx: usize,
    host: String,
) -> bool {
    let has_direct_same_source = candidates.iter().enumerate().any(|(i, c)| {
        i != idx
            && c.active
            && c.playback_type != PlaybackType::Video
            && !c.is_webview()
            && clean_source_name(&c.raw_id).eq_ignore_ascii_case(&host)
    });
    if has_direct_same_source {
        return false;
    }
    if let Some(candidate) = candidates.get_mut(idx) {
        candidate.raw_id = host;
        candidate.from_webview = true;
        return true;
    }
    false
}

#[cfg(any(windows, test))]
fn is_webview2_exe(name: &str) -> bool {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .eq_ignore_ascii_case("msedgewebview2.exe")
}

#[cfg(any(windows, test))]
fn is_native_smtc_or_drm_worker(name: &str) -> bool {
    let base = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    stem.eq_ignore_ascii_case("sc-drm-worker")
        || stem.eq_ignore_ascii_case("soundcloud-native")
        || stem.eq_ignore_ascii_case("soundcloud-native-ui")
}

#[cfg(any(windows, test))]
fn root_webview_music_host(processes: &[(u32, u32, String)], start_pid: u32) -> Option<String> {
    let find = |pid: u32| processes.iter().find(|(p, _, _)| *p == pid);
    let mut pid = start_pid;
    for _ in 0..16 {
        let (_, ppid, name) = find(pid)?;
        if !is_webview2_exe(name) {
            if is_native_smtc_or_drm_worker(name) {
                return None;
            }
            let source = clean_source_name(name);
            return is_trusted_music_source(&source).then_some(source);
        }
        if *ppid == 0 || *ppid == pid {
            return None;
        }
        pid = *ppid;
    }
    None
}

/// Attributes a generic `WebView2` SMTC session to a trusted music app such as
/// `soundcloud-rs.exe`, even when unrelated WebView2 hosts (Widgets, Teams, Outlook)
/// are running or the player is paused.
#[cfg(any(windows, test))]
pub(crate) fn resolve_webview_host_from_processes(
    processes: &[(u32, u32, String)],
    audio_pids: &[u32],
) -> Option<String> {
    let mut matched = Vec::new();
    for &pid in audio_pids {
        if let Some((_, _, name)) = processes.iter().find(|(p, _, _)| *p == pid)
            && is_webview2_exe(name)
            && let Some(source) = root_webview_music_host(processes, pid)
            && !matched.contains(&source)
        {
            matched.push(source);
        }
    }
    if matched.len() == 1 {
        return matched.into_iter().next();
    }

    matched.clear();
    for (pid, _, name) in processes {
        if is_webview2_exe(name)
            && let Some(source) = root_webview_music_host(processes, *pid)
            && !matched.contains(&source)
        {
            matched.push(source);
        }
    }
    (matched.len() == 1).then(|| matched.remove(0))
}

#[cfg(windows)]
pub mod winrt {
    use super::*;
    use windows::Media::{MediaPlaybackAutoRepeatMode, MediaPlaybackType};

    struct ComApartment(bool);

    impl ComApartment {
        fn init_multithreaded() -> Self {
            // SAFETY: balanced by CoUninitialize in Drop when CoInitializeEx succeeded.
            Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: paired with successful CoInitializeEx on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn webview_audio_pids() -> (Vec<u32>, Vec<u32>) {
        use windows::Win32::Media::Audio::{
            AudioSessionStateActive, AudioSessionStateInactive, IAudioSessionControl2,
            IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, eMultimedia, eRender,
        };
        use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
        use windows_core::Interface;

        let _com = ComApartment::init_multithreaded();
        let mut active = Vec::new();
        let mut inactive = Vec::new();
        // SAFETY: local COM interfaces are confined to this call inside an initialized apartment.
        unsafe {
            let Ok(enumerator) =
                CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            else {
                return (active, inactive);
            };
            let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) else {
                return (active, inactive);
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                return (active, inactive);
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                return (active, inactive);
            };
            let Ok(count) = sessions.GetCount() else {
                return (active, inactive);
            };
            for idx in 0..count {
                let Ok(control) = sessions.GetSession(idx) else {
                    continue;
                };
                let Ok(state) = control.GetState() else {
                    continue;
                };
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = control2.GetProcessId() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                if state == AudioSessionStateActive {
                    active.push(pid);
                } else if state == AudioSessionStateInactive {
                    inactive.push(pid);
                }
            }
        }
        (active, inactive)
    }

    /// GSMTC exposes an AUMID, not a PID. Resolve `msedgewebview2.exe` via its
    /// audio session PID when available, falling back to non-WebView2 ancestor
    /// executables across the process snapshot (so paused players like
    /// `soundcloud-rs.exe` stay identified even alongside Windows Widgets).
    fn resolve_webview_music_host() -> Option<String> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };

        let mut processes = Vec::new();
        // SAFETY: snapshot handle is owned locally and closed immediately after iteration.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut available = Process32FirstW(snapshot, &mut entry).is_ok();
            while available {
                let length = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                processes.push((
                    entry.th32ProcessID,
                    entry.th32ParentProcessID,
                    String::from_utf16_lossy(&entry.szExeFile[..length]),
                ));
                available = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }

        let (active, inactive) = webview_audio_pids();
        resolve_webview_host_from_processes(&processes, &active)
            .or_else(|| resolve_webview_host_from_processes(&processes, &inactive))
    }

    fn classify(kind: Option<MediaPlaybackType>) -> PlaybackType {
        match kind {
            Some(MediaPlaybackType::Music) => PlaybackType::Music,
            Some(MediaPlaybackType::Video) => PlaybackType::Video,
            _ => PlaybackType::Unknown,
        }
    }
    use std::{
        future::Future,
        pin::Pin,
        task::{Context, Poll, Waker},
        time::Instant,
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicU8, Ordering},
        },
        thread::{self, Thread},
    };
    use tokio::sync::watch;
    use windows::{
        Foundation::TypedEventHandler,
        Media::Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as Manager,
            GlobalSystemMediaTransportControlsSessionMediaProperties as Properties,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
        },
        Storage::Streams::DataReader,
        Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    };

    const SESSION: u8 = 1;
    const METADATA: u8 = 2;
    const PLAYBACK: u8 = 4;
    const STOP: u8 = 8;
    const ASYNC: u8 = 16;
    const COMMAND: u8 = 32;
    const PEER_CHANGE: u8 = 64;
    const TIMELINE: u8 = 128;

    const WEBVIEW_HOST_RETRY: std::time::Duration = std::time::Duration::from_secs(2);
    const WEBVIEW_HOST_TTL: std::time::Duration = std::time::Duration::from_secs(30);

    #[derive(Default)]
    pub(super) struct WebViewHostCache {
        raw_ids: Vec<String>,
        host: Option<String>,
        resolved_at: Option<Instant>,
    }

    impl WebViewHostCache {
        pub(super) fn resolve(
            &mut self,
            raw_ids: &[String],
            now: Instant,
            force: bool,
            resolver: impl FnOnce() -> Option<String>,
        ) -> Option<String> {
            let same_sessions = self.raw_ids.as_slice() == raw_ids;
            let reuse = same_sessions
                && !force
                && match (&self.host, self.resolved_at) {
                    (Some(_), Some(at)) => now.saturating_duration_since(at) < WEBVIEW_HOST_TTL,
                    (Some(_), None) => false,
                    (None, Some(at)) => now.saturating_duration_since(at) < WEBVIEW_HOST_RETRY,
                    (None, None) => false,
                };
            if reuse {
                return self.host.clone();
            }
            self.raw_ids.clear();
            self.raw_ids.extend(raw_ids.iter().cloned());
            self.host = resolver();
            self.resolved_at = Some(now);
            self.host.clone()
        }

        pub(super) fn clear(&mut self) {
            self.raw_ids.clear();
            self.host = None;
            self.resolved_at = None;
        }
    }

    const SOUNDCLOUD_CONTROL_PIPE: &str = r"\\.\pipe\soundcloud-rs-control";
    const MODE_CMD_GRACE: std::time::Duration = std::time::Duration::from_millis(800);
    const MAX_BRIDGE_LINE_BYTES: usize = 4096;
    const MAX_PENDING_BRIDGE_CMDS: usize = 16;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct BridgeSnapshot {
        pub(super) connected: bool,
        pub(super) has_state: bool,
        pub(super) repeat: RepeatMode,
        pub(super) shuffle: bool,
    }

    pub(super) fn parse_bridge_state_line(line: &[u8]) -> Option<(RepeatMode, bool)> {
        let value: serde_json::Value = serde_json::from_slice(line).ok()?;
        let repeat = match value.get("repeat").and_then(|v| v.as_str())? {
            "all" => RepeatMode::All,
            "one" => RepeatMode::One,
            "off" => RepeatMode::Off,
            _ => return None,
        };
        let shuffle = value.get("shuffle").and_then(|v| v.as_bool())?;
        Some((repeat, shuffle))
    }

    pub(super) fn encode_bridge_command(command: SmtcCommand) -> Option<Vec<u8>> {
        let payload = match command {
            SmtcCommand::SetRepeat(mode) => {
                let mode = match mode {
                    RepeatMode::Off => "off",
                    RepeatMode::All => "all",
                    RepeatMode::One => "one",
                };
                serde_json::json!({ "cmd": "set_repeat", "mode": mode })
            }
            SmtcCommand::SetShuffle(active) => {
                serde_json::json!({ "cmd": "set_shuffle", "active": active })
            }
            _ => return None,
        };
        let mut bytes = serde_json::to_vec(&payload).ok()?;
        bytes.push(b'\n');
        Some(bytes)
    }

    pub(super) fn resolve_mode_with_grace<T: Copy + Eq>(
        authoritative: Option<T>,
        local: &mut T,
        grace: &mut Option<(T, Instant)>,
        now: Instant,
    ) -> T {
        if let Some((target, deadline)) = *grace {
            if authoritative == Some(target) {
                *grace = None;
                *local = target;
                return target;
            }
            if now < deadline {
                *local = target;
                return target;
            }
            *grace = None;
        }
        if let Some(auth) = authoritative {
            *local = auth;
            return auth;
        }
        *local
    }

    pub(super) fn resolve_authoritative_modes(
        bridge: BridgeSnapshot,
        can_shuffle: bool,
        can_repeat: bool,
        native_shuffle: Option<bool>,
        native_repeat: Option<RepeatMode>,
        native_shuffle_seen: &mut bool,
        native_repeat_seen: &mut bool,
    ) -> (Option<bool>, Option<RepeatMode>) {
        if native_shuffle == Some(true) {
            *native_shuffle_seen = true;
        }
        if matches!(native_repeat, Some(RepeatMode::All | RepeatMode::One)) {
            *native_repeat_seen = true;
        }
        let auth_shuffle = if bridge.has_state {
            Some(bridge.shuffle)
        } else if can_shuffle || *native_shuffle_seen {
            native_shuffle
        } else {
            None
        };
        let auth_repeat = if bridge.has_state {
            Some(bridge.repeat)
        } else if can_repeat || *native_repeat_seen {
            native_repeat
        } else {
            None
        };
        (auth_shuffle, auth_repeat)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BridgeCmdKind {
        SetShuffle,
        SetRepeat,
        Next,
        Previous,
        Other,
    }

    impl BridgeCmdKind {
        fn from_command(command: SmtcCommand) -> Self {
            match command {
                SmtcCommand::SetShuffle(_) => Self::SetShuffle,
                SmtcCommand::SetRepeat(_) => Self::SetRepeat,
                SmtcCommand::Next => Self::Next,
                SmtcCommand::Previous => Self::Previous,
                _ => Self::Other,
            }
        }

        fn is_idempotent(self) -> bool {
            matches!(self, Self::SetShuffle | Self::SetRepeat)
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct QueuedBridgeCmd {
        pub(super) kind: BridgeCmdKind,
        pub(super) payload: Vec<u8>,
        pub(super) connection_gen: u64,
        pub(super) session_gen: u64,
    }

    #[derive(Debug, Default)]
    pub(super) struct BridgeCommandQueue {
        items: std::collections::VecDeque<QueuedBridgeCmd>,
    }

    impl BridgeCommandQueue {
        pub(super) fn push(&mut self, item: QueuedBridgeCmd) -> bool {
            if item.kind.is_idempotent() {
                for existing in self.items.iter_mut().rev() {
                    if !existing.kind.is_idempotent() {
                        break;
                    }
                    if existing.kind == item.kind
                        && existing.connection_gen == item.connection_gen
                        && existing.session_gen == item.session_gen
                    {
                        existing.payload = item.payload;
                        return true;
                    }
                }
            }
            if self.items.len() >= MAX_PENDING_BRIDGE_CMDS {
                return false;
            }
            self.items.push_back(item);
            true
        }

        pub(super) fn pop_valid(
            &mut self,
            connection_gen: u64,
            session_gen: u64,
        ) -> Option<QueuedBridgeCmd> {
            while let Some(item) = self.items.pop_front() {
                if item.connection_gen == connection_gen && item.session_gen == session_gen {
                    return Some(item);
                }
            }
            None
        }

        pub(super) fn discard_stale(&mut self, connection_gen: u64, session_gen: u64) {
            self.items.retain(|item| {
                item.connection_gen == connection_gen && item.session_gen == session_gen
            });
        }

        pub(super) fn clear(&mut self) {
            self.items.clear();
        }

        #[cfg(test)]
        pub(super) fn len(&self) -> usize {
            self.items.len()
        }
    }

    #[derive(Debug, Default)]
    pub(super) struct BridgeShared {
        pub(super) snapshot: BridgeSnapshot,
        pub(super) connection_gen: u64,
        pub(super) session_gen: u64,
        pub(super) shutdown: bool,
        pub(super) queue: BridgeCommandQueue,
    }

    impl BridgeShared {
        pub(super) fn new(session_gen: u64) -> Self {
            Self {
                session_gen,
                ..Self::default()
            }
        }

        pub(super) fn try_enqueue(&mut self, command: SmtcCommand, session_gen: u64) -> bool {
            let Some(payload) = encode_bridge_command(command) else {
                return false;
            };
            if self.shutdown || !self.snapshot.connected || self.session_gen != session_gen {
                return false;
            }
            self.queue.push(QueuedBridgeCmd {
                kind: BridgeCmdKind::from_command(command),
                payload,
                connection_gen: self.connection_gen,
                session_gen,
            })
        }

        pub(super) fn on_connected(&mut self) -> u64 {
            self.connection_gen = self.connection_gen.wrapping_add(1).max(1);
            self.snapshot.connected = true;
            // Discard commands belonging to any earlier disconnected/dead pipe.
            self.queue.clear();
            self.connection_gen
        }

        pub(super) fn on_disconnected(&mut self) -> bool {
            self.queue.clear();
            if self.snapshot.connected || self.snapshot.has_state {
                self.snapshot.connected = false;
                self.snapshot.has_state = false;
                true
            } else {
                false
            }
        }

        pub(super) fn set_session_gen(&mut self, session_gen: u64) {
            if self.session_gen != session_gen {
                self.session_gen = session_gen;
                self.snapshot.has_state = false;
                self.queue.discard_stale(self.connection_gen, session_gen);
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct ModeDeadlines {
        pub(super) soundcloud_gap: Option<Instant>,
        pub(super) repeat_deadline: Option<Instant>,
        pub(super) shuffle_grace: Option<(bool, Instant)>,
        pub(super) repeat_grace: Option<(RepeatMode, Instant)>,
        pub(super) artwork_retry: Option<Instant>,
        // A notification can race the property cache. One reread, never a ticker.
        pub(super) timeline_retry: Option<Instant>,
        /// Bounded post-Next/Previous metadata reconciliation (`stage` 1 at 250ms, stage 2 at 900ms).
        pub(super) skip_reconcile: Option<(u8, Instant)>,
        /// Retries unresolved WebView2 host discovery once after `WEBVIEW_HOST_RETRY`.
        pub(super) webview_retry: Option<Instant>,
    }

    impl ModeDeadlines {
        pub(super) fn arm_skip_reconcile(&mut self, now: Instant) {
            self.skip_reconcile = Some((1, now + std::time::Duration::from_millis(250)));
        }

        /// Consumes any deadlines that have reached `now` once, returning
        /// `(event_bits, soundcloud_gap_expired)`. Unexpired deadlines remain armed.
        pub(super) fn poll(&mut self, now: Instant) -> (u8, bool) {
            let mut events = 0u8;
            let mut gap_expired = false;
            if self.webview_retry.is_some_and(|deadline| now >= deadline) {
                self.webview_retry = None;
                events |= SESSION;
            }
            if self.soundcloud_gap.is_some_and(|deadline| now >= deadline) {
                self.soundcloud_gap = None;
                events |= SESSION;
                gap_expired = true;
            }
            if self.repeat_deadline.is_some_and(|deadline| now >= deadline) {
                self.repeat_deadline = None;
                events |= PLAYBACK;
            }
            if self
                .shuffle_grace
                .is_some_and(|(_, deadline)| now >= deadline)
            {
                self.shuffle_grace = None;
                events |= PLAYBACK;
            }
            if self
                .repeat_grace
                .is_some_and(|(_, deadline)| now >= deadline)
            {
                self.repeat_grace = None;
                events |= PLAYBACK;
            }
            if self.timeline_retry.is_some_and(|deadline| now >= deadline) {
                self.timeline_retry = None;
                events |= PLAYBACK;
            }
            if self.artwork_retry.is_some_and(|deadline| now >= deadline) {
                self.artwork_retry = None;
                events |= METADATA;
            }
            if let Some((stage, deadline)) = self.skip_reconcile
                && now >= deadline
            {
                events |= METADATA;
                if stage == 1 {
                    self.skip_reconcile = Some((2, now + std::time::Duration::from_millis(650)));
                } else {
                    self.skip_reconcile = None;
                }
            }
            (events, gap_expired)
        }

        pub(super) fn next_wake(&self) -> Option<Instant> {
            [
                self.soundcloud_gap,
                self.repeat_deadline,
                self.shuffle_grace.map(|(_, d)| d),
                self.repeat_grace.map(|(_, d)| d),
                self.artwork_retry,
                self.timeline_retry,
                self.skip_reconcile.map(|(_, d)| d),
                self.webview_retry,
            ]
            .into_iter()
            .flatten()
            .min()
        }

        pub(super) fn clear_mode_graces(&mut self) {
            self.shuffle_grace = None;
            self.repeat_grace = None;
        }

        pub(super) fn clear_playback_deadlines(&mut self) {
            self.repeat_deadline = None;
            self.shuffle_grace = None;
            self.repeat_grace = None;
            self.artwork_retry = None;
            self.timeline_retry = None;
            self.skip_reconcile = None;
        }
    }

    struct SoundCloudBridgeClient {
        shared: Arc<std::sync::Mutex<BridgeShared>>,
        cmd_notify: Arc<tokio::sync::Notify>,
        shutdown_tx: watch::Sender<bool>,
    }

    impl SoundCloudBridgeClient {
        fn start(pipe_name: String, wake: Wake, session_gen: u64) -> Self {
            let shared = Arc::new(std::sync::Mutex::new(BridgeShared::new(session_gen)));
            let cmd_notify = Arc::new(tokio::sync::Notify::new());
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let worker_shared = Arc::clone(&shared);
            let worker_notify = Arc::clone(&cmd_notify);
            let _ = thread::Builder::new()
                .name("sc-bridge-client".into())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_io()
                        .enable_time()
                        .build()
                    else {
                        return;
                    };
                    rt.block_on(Self::run(
                        pipe_name,
                        worker_shared,
                        worker_notify,
                        shutdown_rx,
                        wake,
                    ));
                });
            Self {
                shared,
                cmd_notify,
                shutdown_tx,
            }
        }

        fn snapshot(&self) -> BridgeSnapshot {
            self.shared
                .lock()
                .map(|guard| guard.snapshot)
                .unwrap_or_default()
        }

        /// Atomically checks connection + session generation and enqueues the
        /// command under one lock so only one transport ever accepts it.
        fn try_send(&self, command: SmtcCommand, session_gen: u64) -> bool {
            let accepted = self
                .shared
                .lock()
                .is_ok_and(|mut st| st.try_enqueue(command, session_gen));
            if accepted {
                self.cmd_notify.notify_one();
            }
            accepted
        }

        fn set_session_gen(&self, session_gen: u64) {
            if let Ok(mut st) = self.shared.lock() {
                st.set_session_gen(session_gen);
                self.cmd_notify.notify_one();
            }
        }

        async fn write_all(
            pipe: &tokio::net::windows::named_pipe::NamedPipeClient,
            mut data: &[u8],
        ) -> std::io::Result<()> {
            use std::io::ErrorKind;
            while !data.is_empty() {
                pipe.writable().await?;
                match pipe.try_write(data) {
                    Ok(0) => {
                        return Err(std::io::Error::new(
                            ErrorKind::WriteZero,
                            "soundcloud control pipe closed",
                        ));
                    }
                    Ok(n) => data = &data[n..],
                    Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        async fn run(
            pipe_name: String,
            shared: Arc<std::sync::Mutex<BridgeShared>>,
            cmd_notify: Arc<tokio::sync::Notify>,
            shutdown_rx: watch::Receiver<bool>,
            wake: Wake,
        ) {
            Self::run_with(
                pipe_name,
                shared,
                cmd_notify,
                shutdown_rx,
                wake,
                |client, data| Box::pin(Self::write_all(client, data)),
            )
            .await;
        }

        async fn run_with<F>(
            pipe_name: String,
            shared: Arc<std::sync::Mutex<BridgeShared>>,
            cmd_notify: Arc<tokio::sync::Notify>,
            mut shutdown_rx: watch::Receiver<bool>,
            wake: Wake,
            mut write_fn: F,
        ) where
            F: for<'a> FnMut(
                &'a tokio::net::windows::named_pipe::NamedPipeClient,
                &'a [u8],
            )
                -> Pin<Box<dyn Future<Output = std::io::Result<()>> + Send + 'a>>,
        {
            use std::io::ErrorKind;
            use std::time::Duration;
            use tokio::net::windows::named_pipe::ClientOptions;

            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let client = match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => c,
                    Err(_) => {
                        let changed = shared.lock().is_ok_and(|mut st| st.on_disconnected());
                        if changed {
                            wake.notify(PLAYBACK);
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                            _ = shutdown_rx.changed() => break,
                        }
                        continue;
                    }
                };

                let conn_gen = shared
                    .lock()
                    .map(|mut st| st.on_connected())
                    .unwrap_or_default();
                wake.notify(PLAYBACK);

                let mut buf = [0u8; 1024];
                let mut line = Vec::with_capacity(256);
                let mut write_failed = false;
                loop {
                    // Drain any valid queued commands for this connection/session generation.
                    loop {
                        let next_cmd = shared.lock().ok().and_then(|mut st| {
                            let sgen = st.session_gen;
                            st.queue.pop_valid(conn_gen, sgen)
                        });
                        let Some(item) = next_cmd else {
                            break;
                        };
                        let valid = || {
                            shared.lock().is_ok_and(|st| {
                                !st.shutdown
                                    && st.session_gen == item.session_gen
                                    && st.connection_gen == item.connection_gen
                            })
                        };
                        if !valid() {
                            break;
                        }
                        // Once claimed there is no fallback, even if a partial write fails.
                        let write = write_fn(&client, &item.payload);
                        tokio::pin!(write);
                        let ok = loop {
                            tokio::select! {biased;
                                _=shutdown_rx.changed()=>return,
                                _=cmd_notify.notified()=>if !valid(){break false;},
                                result=&mut write=>break result.is_ok(),
                            }
                        };
                        if !ok {
                            write_failed = true;
                            break;
                        }
                    }
                    if write_failed {
                        break;
                    }
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        _ = cmd_notify.notified() => {}
                        ready = client.readable() => {
                            if ready.is_err() {
                                break;
                            }
                            match client.try_read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    for &byte in &buf[..n] {
                                        if byte == b'\n' {
                                            if let Some((repeat, shuffle)) = parse_bridge_state_line(&line) {
                                                let changed = shared.lock().is_ok_and(|mut st| {
                                                    let next = BridgeSnapshot {
                                                        connected: true,
                                                        has_state: true,
                                                        repeat,
                                                        shuffle,
                                                    };
                                                    if st.snapshot != next {
                                                        st.snapshot = next;
                                                        true
                                                    } else {
                                                        false
                                                    }
                                                });
                                                if changed {
                                                    wake.notify(PLAYBACK);
                                                }
                                            }
                                            line.clear();
                                        } else if line.len() < MAX_BRIDGE_LINE_BYTES {
                                            line.push(byte);
                                        }
                                    }
                                }
                                Err(e) if e.kind() == ErrorKind::WouldBlock => continue,
                                Err(_) => break,
                            }
                        }
                    }
                }

                let changed = shared.lock().is_ok_and(|mut st| st.on_disconnected());
                if changed {
                    wake.notify(PLAYBACK);
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                let backoff = if write_failed {
                    Duration::from_secs(2)
                } else {
                    Duration::from_millis(800)
                };
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown_rx.changed() => break,
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn run_bridge_for_test_with_first_write_fail(
        pipe_name: String,
        shared: Arc<std::sync::Mutex<BridgeShared>>,
        cmd_notify: Arc<tokio::sync::Notify>,
        shutdown_rx: watch::Receiver<bool>,
        wake: Wake,
    ) {
        let mut fail_once = true;
        SoundCloudBridgeClient::run_with(
            pipe_name,
            shared,
            cmd_notify,
            shutdown_rx,
            wake,
            move |client, data| {
                if fail_once {
                    fail_once = false;
                    return Box::pin(async {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "simulated write failure after handshake",
                        ))
                    });
                }
                Box::pin(SoundCloudBridgeClient::write_all(client, data))
            },
        )
        .await;
    }

    #[cfg(test)]
    pub(super) async fn run_bridge_for_test(
        pipe_name: String,
        shared: Arc<std::sync::Mutex<BridgeShared>>,
        cmd_notify: Arc<tokio::sync::Notify>,
        shutdown_rx: watch::Receiver<bool>,
        wake: Wake,
    ) {
        SoundCloudBridgeClient::run(pipe_name, shared, cmd_notify, shutdown_rx, wake).await;
    }

    impl Drop for SoundCloudBridgeClient {
        fn drop(&mut self) {
            if let Ok(mut st) = self.shared.lock() {
                st.shutdown = true;
                st.on_disconnected();
            }
            let _ = self.shutdown_tx.send(true);
            self.cmd_notify.notify_waiters();
        }
    }

    #[derive(Clone, Debug)]
    pub(super) struct CommandWake(Wake);

    impl CommandWake {
        pub(super) fn wake(&self) {
            self.0.notify(COMMAND);
        }

        pub(super) fn wake_session(&self) {
            self.0.notify(SESSION);
        }
    }

    #[derive(Clone, Debug)]
    pub(super) struct Wake {
        pending: Arc<AtomicU8>,
        thread: Thread,
    }

    impl Wake {
        #[cfg(test)]
        pub(super) fn for_test() -> Self {
            Self {
                pending: Arc::new(AtomicU8::new(0)),
                thread: thread::current(),
            }
        }
        fn notify(&self, event: u8) {
            self.pending.fetch_or(event, Ordering::Release);
            self.thread.unpark();
        }

        fn handler<
            S: windows::core::RuntimeType + 'static,
            A: windows::core::RuntimeType + 'static,
        >(
            &self,
            event: u8,
        ) -> TypedEventHandler<S, A> {
            let wake = self.clone();
            TypedEventHandler::new(move |_, _| {
                wake.notify(event);
                Ok(())
            })
        }
    }

    impl std::task::Wake for Wake {
        fn wake(self: Arc<Self>) {
            self.notify(ASYNC);
        }
    }

    type Metadata = Pin<Box<dyn Future<Output = windows::core::Result<Properties>>>>;
    type Artwork = Pin<Box<dyn Future<Output = ThumbnailLoad>>>;

    struct Subscription {
        session: Session,
        media: Option<i64>,
        playback: Option<i64>,
        timeline: Option<i64>,
    }

    impl Subscription {
        fn new(session: Session, wake: &Wake) -> windows::core::Result<Self> {
            Self::with_events(session, wake, METADATA, PLAYBACK)
        }

        fn session_watcher(session: Session, wake: &Wake) -> windows::core::Result<Self> {
            let mut sub = Self {
                session,
                media: None,
                playback: None,
                timeline: None,
            };
            sub.playback = Some(
                sub.session
                    .PlaybackInfoChanged(&wake.handler(PEER_CHANGE))?,
            );
            Ok(sub)
        }

        fn with_events(
            session: Session,
            wake: &Wake,
            media_event: u8,
            playback_event: u8,
        ) -> windows::core::Result<Self> {
            let mut sub = Self {
                session,
                media: None,
                playback: None,
                timeline: None,
            };
            sub.media = Some(
                sub.session
                    .MediaPropertiesChanged(&wake.handler(media_event))?,
            );
            sub.playback = Some(
                sub.session
                    .PlaybackInfoChanged(&wake.handler(playback_event))?,
            );
            if playback_event != SESSION {
                sub.timeline = Some(
                    sub.session
                        .TimelinePropertiesChanged(&wake.handler(TIMELINE))?,
                );
            }
            Ok(sub)
        }
    }

    impl Drop for Subscription {
        fn drop(&mut self) {
            if let Some(token) = self.media {
                let _ = self.session.RemoveMediaPropertiesChanged(token);
            }
            if let Some(token) = self.playback {
                let _ = self.session.RemovePlaybackInfoChanged(token);
            }
            if let Some(token) = self.timeline {
                let _ = self.session.RemoveTimelinePropertiesChanged(token);
            }
        }
    }

    pub struct WindowsSmtcListener(Wake);

    impl Drop for WindowsSmtcListener {
        fn drop(&mut self) {
            self.0.notify(STOP);
        }
    }

    pub(super) fn classify_diagnostic(
        candidates: &[SessionCandidate],
        chosen: Option<usize>,
    ) -> SmtcDiagnostic {
        if candidates.is_empty() {
            return SmtcDiagnostic::NoSessions;
        }
        let Some(idx) = chosen else {
            return SmtcDiagnostic::AllInactiveOrVideo;
        };
        let source = clean_source_name(&candidates[idx].raw_id);
        if is_trusted_music_source(&source) {
            SmtcDiagnostic::Selected { source }
        } else if source == "WebView2" {
            SmtcDiagnostic::UntrustedSource { kind: "webview2" }
        } else if matches!(
            source.as_str(),
            "Chrome" | "Edge" | "Firefox" | "Brave" | "Opera" | "Vivaldi" | "Arc" | "VLC"
        ) {
            SmtcDiagnostic::UntrustedSource {
                kind: "browser_or_video",
            }
        } else {
            SmtcDiagnostic::UntrustedSource { kind: "unknown" }
        }
    }

    impl WindowsSmtcListener {
        pub fn start(
            sender: watch::Sender<Option<MediaTrack>>,
        ) -> std::io::Result<(Self, SmtcController)> {
            let pending = Arc::new(AtomicU8::new(SESSION));
            let updates = pending.clone();
            let (cmd_tx, _cmd_rx) = std::sync::mpsc::sync_channel(SmtcController::MAX_QUEUE);
            let guarded_queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
            let worker_queue = Arc::clone(&guarded_queue);
            let preferred_player = Arc::new(std::sync::Mutex::new(None));
            let worker_pref = Arc::clone(&preferred_player);
            let session_gen_atom = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let worker_session_gen = Arc::clone(&session_gen_atom);
            let diagnostic = Arc::new(std::sync::Mutex::new(SmtcDiagnostic::NoSessions));
            let worker_diag = Arc::clone(&diagnostic);
            let worker = thread::Builder::new()
                .name("windows-smtc".into())
                .spawn(move || {
                    // SAFETY: the worker owns the apartment and releases it after the WinRT objects.
                    let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                        .ok()
                        .and_then(|()| {
                            let result = listen(
                                &sender,
                                &worker_queue,
                                &worker_pref,
                                &worker_session_gen,
                                &worker_diag,
                                Wake {
                                    pending: updates,
                                    thread: thread::current(),
                                },
                            );
                            unsafe { CoUninitialize() };
                            result
                        });
                    if let Err(error) = result {
                        tracing::warn!(%error, "Windows SMTC media detection unavailable");
                        sender.send_if_modified(|track| track.take().is_some());
                    }
                })?;
            let wake = Wake {
                pending,
                thread: worker.thread().clone(),
            };
            let controller = SmtcController {
                sender: cmd_tx,
                preferred_player,
                session_gen: session_gen_atom,
                diagnostic,
                guarded_queue: Some(guarded_queue),
                wake: Some(CommandWake(wake.clone())),
            };
            Ok((Self(wake), controller))
        }
    }

    fn from_winrt_repeat(mode: MediaPlaybackAutoRepeatMode) -> RepeatMode {
        match mode {
            MediaPlaybackAutoRepeatMode::List => RepeatMode::All,
            MediaPlaybackAutoRepeatMode::Track => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }

    fn to_winrt_repeat(mode: RepeatMode) -> MediaPlaybackAutoRepeatMode {
        match mode {
            RepeatMode::Off => MediaPlaybackAutoRepeatMode::None,
            RepeatMode::All => MediaPlaybackAutoRepeatMode::List,
            RepeatMode::One => MediaPlaybackAutoRepeatMode::Track,
        }
    }

    type SeekResult = Pin<Box<dyn Future<Output = bool>>>;

    fn seek_ticks(session: &Session, ms: u64) -> i64 {
        let ticks = i64::try_from(ms.saturating_mul(10_000)).unwrap_or(i64::MAX);
        let start = session
            .GetTimelineProperties()
            .and_then(|t| t.StartTime())
            .map_or(0, |t| t.Duration);
        start.saturating_add(ticks)
    }

    fn dispatch_command(session: &Session, command: SmtcCommand) {
        let outcome = match command {
            SmtcCommand::TogglePlayPause => session.TryTogglePlayPauseAsync().map(|_| ()),
            SmtcCommand::Next => session.TrySkipNextAsync().map(|_| ()),
            SmtcCommand::Previous => session.TrySkipPreviousAsync().map(|_| ()),
            SmtcCommand::SeekMs(ms)
            | SmtcCommand::Seek {
                position_ms: ms, ..
            } => session
                .TryChangePlaybackPositionAsync(seek_ticks(session, ms))
                .map(|_| ()),
            SmtcCommand::SetShuffle(active) => {
                session.TryChangeShuffleActiveAsync(active).map(|_| ())
            }
            SmtcCommand::SetRepeat(mode) => session
                .TryChangeAutoRepeatModeAsync(to_winrt_repeat(mode))
                .map(|_| ()),
        };
        if let Err(error) = outcome {
            tracing::debug!(target: "yapfast_media", ?command, %error, "SMTC transport command ignored");
        }
    }

    fn listen(
        sender: &watch::Sender<Option<MediaTrack>>,
        cmd_queue: &super::GuardedCommandQueue,
        preferred_player: &Arc<std::sync::Mutex<Option<String>>>,
        active_session_gen: &Arc<std::sync::atomic::AtomicU64>,
        diagnostic: &Arc<std::sync::Mutex<SmtcDiagnostic>>,
        wake: Wake,
    ) -> windows::core::Result<()> {
        let clear_queue = || {
            if let Ok(mut q) = cmd_queue.lock() {
                q.clear();
            }
        };
        let manager = Manager::RequestAsync()?.join()?;
        let current_token = manager.CurrentSessionChanged(&wake.handler(SESSION))?;
        let sessions_token = manager.SessionsChanged(&wake.handler(SESSION));
        let result = sessions_token.as_ref().map(|_| ()).map_err(Clone::clone);
        if result.is_ok() {
            let mut subscription: Option<Subscription> = None;
            let mut peer_watchers: Vec<Subscription> = Vec::new();
            let mut webview_host_cache = WebViewHostCache::default();
            let mut state = MediaSessionState::new();
            let mut metadata_dirty = true;
            let mut metadata_from_retry = false;
            let mut last_timeline: Option<TimelineSample> = None;
            let mut track_identity: Option<TrackIdentity> = None;
            let mut track_gen: u64 = 1;
            let mut observation = crate::activity::MediaObservation::default();
            let mut requested = None;
            let mut stale_timeline = None;
            let mut deadlines = ModeDeadlines::default();
            let mut local_shuffle = false;
            let mut local_repeat = RepeatMode::Off;
            let mut native_shuffle_seen = false;
            let mut native_repeat_seen = false;
            let mut session_gen: u64 = 1;
            let mut sc_bridge: Option<SoundCloudBridgeClient> = None;
            let mut last_repeat_seek: Option<Instant> = None;
            let mut was_paused = false;
            let mut metadata: Option<(bool, Metadata)> = None;
            let mut seeking: Option<(u64, SeekResult)> = None;
            let mut artwork: Option<(u64, TrackIdentity, bool, Artwork)> = None;
            let mut artwork_cache = ArtworkCache::default();
            let mut artwork_tracker = ArtworkTracker::default();
            let async_waker = Waker::from(Arc::new(wake.clone()));
            loop {
                let mut events = wake.pending.swap(0, Ordering::AcqRel);
                let external_metadata = events & METADATA != 0;
                let now = Instant::now();
                let had_artwork_retry = deadlines.artwork_retry.is_some();
                let (deadline_events, gap_expired) = deadlines.poll(now);
                let artwork_retry_fired = had_artwork_retry && deadlines.artwork_retry.is_none();
                let skip_reconcile_fired =
                    (deadline_events & METADATA != 0) && !artwork_retry_fired;
                events |= deadline_events;
                if events & STOP != 0 {
                    break;
                }
                if events == 0 {
                    if let Some(deadline) = deadlines.next_wake() {
                        thread::park_timeout(deadline.saturating_duration_since(now));
                    } else {
                        thread::park();
                    }
                    continue;
                }

                let received = Instant::now();
                if events & (SESSION | PEER_CHANGE) != 0 {
                    let sessions_changed = events & SESSION != 0;
                    let reported = manager.GetCurrentSession().ok();
                    let all_sessions: Vec<Session> = manager
                        .GetSessions()
                        .ok()
                        .map(|list| list.into_iter().collect())
                        .unwrap_or_default();
                    let mut candidates: Vec<SessionCandidate> = all_sessions
                        .iter()
                        .map(|session| {
                            let raw_id = session
                                .SourceAppUserModelId()
                                .map(|id| id.to_string_lossy())
                                .unwrap_or_default();
                            let info = session.GetPlaybackInfo();
                            let active = matches!(
                                info.as_ref().ok().and_then(|i| i.PlaybackStatus().ok()),
                                Some(Status::Playing | Status::Paused)
                            );
                            let playback_type = classify(
                                info.as_ref()
                                    .ok()
                                    .and_then(|i| i.PlaybackType().ok()?.Value().ok()),
                            );
                            let is_reported = reported.as_ref() == Some(session);
                            let from_webview = clean_source_name(&raw_id) == "WebView2";
                            SessionCandidate {
                                raw_id,
                                active,
                                playback_type,
                                reported: is_reported,
                                from_webview,
                            }
                        })
                        .collect();
                    let mut webviews = candidates
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| clean_source_name(&c.raw_id) == "WebView2")
                        .map(|(i, _)| i);
                    if let (Some(idx), None) = (webviews.next(), webviews.next()) {
                        let raw_ids: Vec<String> =
                            candidates.iter().map(|c| c.raw_id.clone()).collect();
                        if let Some(host) = webview_host_cache.resolve(
                            &raw_ids,
                            received,
                            sessions_changed,
                            resolve_webview_music_host,
                        ) {
                            deadlines.webview_retry = None;
                            apply_webview_host_resolution(&mut candidates, idx, host);
                        } else {
                            deadlines
                                .webview_retry
                                .get_or_insert(received + WEBVIEW_HOST_RETRY);
                        }
                    } else {
                        deadlines.webview_retry = None;
                        webview_host_cache.clear();
                    }
                    let pref_player = preferred_player.lock().ok().and_then(|g| g.clone());
                    let chosen_idx =
                        pick_preferred_session_with_pref(&candidates, pref_player.as_deref());
                    let diag = classify_diagnostic(&candidates, chosen_idx);
                    if let Ok(mut slot) = diagnostic.lock() {
                        *slot = diag;
                    }
                    let source = chosen_idx.map(|idx| std::mem::take(&mut candidates[idx].raw_id));
                    let current = chosen_idx.and_then(|idx| all_sessions.get(idx).cloned());
                    let chosen_changed =
                        current.as_ref() != subscription.as_ref().map(|sub| &sub.session);
                    if sessions_changed || chosen_changed {
                        peer_watchers = all_sessions
                            .into_iter()
                            .filter(|session| current.as_ref() != Some(session))
                            .take(16)
                            .filter_map(|session| {
                                Subscription::session_watcher(session, &wake).ok()
                            })
                            .collect();
                    }
                    let prior_source = clean_source_name(&state.source_id);
                    if current.is_none()
                        && !gap_expired
                        && matches!(prior_source.as_str(), "SoundCloud" | "WebView2")
                    {
                        // A track switch can briefly remove the session from Windows;
                        // bridge only the immediate WinRT remove+add pair without quarter-second lag.
                        let deadline = deadlines
                            .soundcloud_gap
                            .get_or_insert_with(|| received + std::time::Duration::from_millis(40));
                        if received < *deadline {
                            continue;
                        }
                    }
                    deadlines.soundcloud_gap = None;
                    if current.as_ref() == subscription.as_ref().map(|sub| &sub.session) {
                        // Update resolved source label (e.g. `msedgewebview2.exe` <-> `SoundCloud`)
                        // in place without tearing down the live session or resetting its timeline.
                        if let Some(id) = source
                            && id != state.source_id
                        {
                            let use_sc_bridge = is_soundcloud_family(&id);
                            state.source_id = id;
                            if use_sc_bridge && sc_bridge.is_none() {
                                sc_bridge = Some(SoundCloudBridgeClient::start(
                                    SOUNDCLOUD_CONTROL_PIPE.to_owned(),
                                    wake.clone(),
                                    session_gen,
                                ));
                            } else if !use_sc_bridge {
                                sc_bridge = None;
                            }
                        }
                    } else {
                        clear_queue();
                        let retain_soundcloud = is_soundcloud_family(&state.source_id)
                            && source.as_deref().is_some_and(is_soundcloud_family);
                        session_gen = session_gen.wrapping_add(1).max(1);
                        track_gen = track_gen.wrapping_add(1).max(1);
                        active_session_gen.store(session_gen, Ordering::Release);
                        observation.session_gen = session_gen;
                        seeking = None;
                        deadlines.timeline_retry = None;
                        subscription = None;
                        artwork_tracker.reset();
                        state.on_session_closed();
                        metadata = None;
                        artwork = None;
                        deadlines.artwork_retry = None;
                        deadlines.skip_reconcile = None;
                        tracing::debug!(target: "yapfast_media", present = current.is_some(), "SMTC session changed");
                        last_timeline = None;
                        track_identity = None;
                        stale_timeline = None;
                        was_paused = false;
                        last_repeat_seek = None;
                        deadlines.repeat_deadline = None;
                        if !retain_soundcloud {
                            local_shuffle = false;
                            local_repeat = RepeatMode::Off;
                            deadlines.clear_mode_graces();
                            native_shuffle_seen = false;
                            native_repeat_seen = false;
                            sc_bridge = None;
                            sender.send_if_modified(|track| track.take().is_some());
                        } else if let Some(bridge) = sc_bridge.as_ref() {
                            bridge.set_session_gen(session_gen);
                        }
                        if let Some((session, id)) = current.zip(source) {
                            let use_sc_bridge = is_soundcloud_family(&id);
                            match Subscription::new(session, &wake) {
                                Ok(sub) => {
                                    tracing::debug!(target: "yapfast_media", "SMTC handlers attached");
                                    subscription = Some(sub);
                                    state.on_session_changed(id);
                                    if use_sc_bridge && sc_bridge.is_none() {
                                        sc_bridge = Some(SoundCloudBridgeClient::start(
                                            SOUNDCLOUD_CONTROL_PIPE.to_owned(),
                                            wake.clone(),
                                            session_gen,
                                        ));
                                    } else if !use_sc_bridge {
                                        sc_bridge = None;
                                    }
                                }
                                Err(error) => {
                                    deadlines.clear_playback_deadlines();
                                    native_shuffle_seen = false;
                                    native_repeat_seen = false;
                                    sc_bridge = None;
                                    sender.send_if_modified(|track| track.take().is_some());
                                    tracing::debug!(%error, "could not subscribe to the Windows media session")
                                }
                            }
                        }
                        metadata_dirty = true;
                        metadata_from_retry = false;
                    }
                }
                if deadlines.soundcloud_gap.is_some() {
                    clear_queue();
                    continue;
                }
                let Some(sub) = &subscription else {
                    deadlines.clear_playback_deadlines();
                    clear_queue();
                    continue;
                };
                if events & COMMAND != 0 {
                    let pending_cmds: Vec<(Option<u64>, SmtcCommand)> = cmd_queue
                        .lock()
                        .map(|mut q| q.drain(..).collect())
                        .unwrap_or_default();
                    for (expected_session, command) in pending_cmds {
                        if let Some(expected) = expected_session
                            && expected != session_gen
                        {
                            continue;
                        }
                        match command {
                            SmtcCommand::Seek {
                                generation,
                                id,
                                position_ms,
                            } => {
                                if generation == track_gen {
                                    let session = sub.session.clone();
                                    seeking = Some((
                                        id,
                                        Box::pin(async move {
                                            match session.TryChangePlaybackPositionAsync(
                                                seek_ticks(&session, position_ms),
                                            ) {
                                                Ok(op) => op.await.unwrap_or(false),
                                                Err(_) => false,
                                            }
                                        }),
                                    ));
                                }
                                continue;
                            }
                            SmtcCommand::SetShuffle(active) => {
                                local_shuffle = active;
                                deadlines.shuffle_grace = Some((active, received + MODE_CMD_GRACE));
                            }
                            SmtcCommand::SetRepeat(mode) => {
                                local_repeat = mode;
                                deadlines.repeat_grace = Some((mode, received + MODE_CMD_GRACE));
                                last_repeat_seek = None;
                            }
                            SmtcCommand::Next | SmtcCommand::Previous => {
                                last_repeat_seek = None;
                                deadlines.arm_skip_reconcile(received);
                            }
                            _ => {}
                        }
                        let bridged = sc_bridge
                            .as_ref()
                            .is_some_and(|bridge| bridge.try_send(command, session_gen));
                        if !bridged {
                            dispatch_command(&sub.session, command);
                        }
                    }
                }
                if external_metadata || skip_reconcile_fired {
                    metadata_dirty = true;
                    metadata_from_retry = false;
                } else if artwork_retry_fired {
                    if !metadata_dirty {
                        metadata_from_retry = true;
                    }
                    metadata_dirty = true;
                }
                let session = &sub.session;
                let info = session.GetPlaybackInfo().ok();
                let playback_type = classify(
                    info.as_ref()
                        .and_then(|info| info.PlaybackType().ok()?.Value().ok()),
                );
                let status = info.as_ref().and_then(|info| info.PlaybackStatus().ok());
                if !matches!(status, Some(Status::Playing | Status::Paused)) {
                    tracing::debug!(target: "yapfast_media", "SMTC playback inactive");
                    clear_queue();
                    subscription = None;
                    metadata_dirty = true;
                    metadata_from_retry = false;
                    metadata = None;
                    artwork = None;
                    artwork_tracker.reset();
                    was_paused = false;
                    last_timeline = None;
                    track_identity = None;
                    stale_timeline = None;
                    last_repeat_seek = None;
                    deadlines.clear_playback_deadlines();
                    session_gen = session_gen.wrapping_add(1).max(1);
                    track_gen = track_gen.wrapping_add(1).max(1);
                    active_session_gen.store(session_gen, Ordering::Release);
                    observation.session_gen = session_gen;
                    sc_bridge = None;
                    state.on_session_closed();
                    sender.send_if_modified(|track| track.take().is_some());
                    wake.notify(SESSION);
                    continue;
                }
                if playback_type == PlaybackType::Video {
                    clear_queue();
                    subscription = None;
                    state.playback_type = PlaybackType::Video;
                    artwork = None;
                    artwork_tracker.reset();
                    metadata = None;
                    metadata_dirty = true;
                    metadata_from_retry = false;
                    last_timeline = None;
                    track_identity = None;
                    stale_timeline = None;
                    last_repeat_seek = None;
                    deadlines.clear_playback_deadlines();
                    session_gen = session_gen.wrapping_add(1).max(1);
                    track_gen = track_gen.wrapping_add(1).max(1);
                    active_session_gen.store(session_gen, Ordering::Release);
                    observation.session_gen = session_gen;
                    sc_bridge = None;
                    state.on_session_closed();
                    sender.send_if_modified(|track| track.take().is_some());
                    wake.notify(SESSION);
                    tracing::debug!(target: "yapfast_media", "SMTC video excluded");
                    continue;
                }
                let controls = info.as_ref().and_then(|info| info.Controls().ok());
                let toggle_enabled = controls
                    .as_ref()
                    .and_then(|c| c.IsPlayPauseToggleEnabled().ok())
                    .unwrap_or(true);
                let play_enabled = controls
                    .as_ref()
                    .and_then(|c| c.IsPlayEnabled().ok())
                    .unwrap_or(toggle_enabled);
                let pause_enabled = controls
                    .as_ref()
                    .and_then(|c| c.IsPauseEnabled().ok())
                    .unwrap_or(toggle_enabled);
                state.can_play = play_enabled;
                state.can_pause = pause_enabled;
                state.can_play_pause = toggle_enabled || play_enabled || pause_enabled;
                state.can_previous = controls
                    .as_ref()
                    .and_then(|c| c.IsPreviousEnabled().ok())
                    .unwrap_or(true);
                state.can_next = controls
                    .as_ref()
                    .and_then(|c| c.IsNextEnabled().ok())
                    .unwrap_or(true);
                state.can_seek = controls
                    .as_ref()
                    .and_then(|c| c.IsPlaybackPositionEnabled().ok())
                    .unwrap_or(true);
                let can_shuffle = controls
                    .as_ref()
                    .and_then(|c| c.IsShuffleEnabled().ok())
                    .unwrap_or(false);
                let can_repeat = controls
                    .as_ref()
                    .and_then(|c| c.IsRepeatEnabled().ok())
                    .unwrap_or(false);
                let native_shuffle = info
                    .as_ref()
                    .and_then(|info| info.IsShuffleActive().ok()?.Value().ok());
                let native_repeat = info
                    .as_ref()
                    .and_then(|info| info.AutoRepeatMode().ok()?.Value().ok())
                    .map(from_winrt_repeat);
                let bridge_snap = sc_bridge
                    .as_ref()
                    .map(SoundCloudBridgeClient::snapshot)
                    .unwrap_or_default();
                let effective_can_shuffle = can_shuffle || bridge_snap.connected;
                let effective_can_repeat = can_repeat || bridge_snap.connected;
                let (auth_shuffle, auth_repeat) = resolve_authoritative_modes(
                    bridge_snap,
                    can_shuffle,
                    can_repeat,
                    native_shuffle,
                    native_repeat,
                    &mut native_shuffle_seen,
                    &mut native_repeat_seen,
                );
                state.can_shuffle = effective_can_shuffle;
                state.can_repeat = effective_can_repeat;
                state.shuffle = resolve_mode_with_grace(
                    auth_shuffle,
                    &mut local_shuffle,
                    &mut deadlines.shuffle_grace,
                    received,
                );
                state.repeat_mode = resolve_mode_with_grace(
                    auth_repeat,
                    &mut local_repeat,
                    &mut deadlines.repeat_grace,
                    received,
                );
                state.on_playback_info_changed(matches!(status, Some(Status::Playing)));
                if metadata_dirty {
                    let from_retry = metadata_from_retry;
                    requested = Some(Instant::now());
                    metadata = session.TryGetMediaPropertiesAsync().ok().map(|operation| {
                        (
                            from_retry,
                            Box::pin(async move { operation.await }) as Metadata,
                        )
                    });
                    metadata_dirty = false;
                    metadata_from_retry = false;
                }
                let mut track_changed = false;
                if let Some((from_retry, pending)) = metadata.as_mut()
                    && let Poll::Ready(result) = pending
                        .as_mut()
                        .poll(&mut Context::from_waker(&async_waker))
                {
                    let from_retry = *from_retry;
                    metadata = None;
                    if let Ok(props) = result {
                        state.playback_type = match classify(
                            props.PlaybackType().ok().and_then(|kind| kind.Value().ok()),
                        ) {
                            PlaybackType::Unknown => playback_type,
                            kind => kind,
                        };
                        let updated = (
                            props
                                .Title()
                                .map(|s| s.to_string_lossy())
                                .unwrap_or_default(),
                            props
                                .Artist()
                                .map(|s| s.to_string_lossy())
                                .unwrap_or_default(),
                            props
                                .AlbumTitle()
                                .map(|s| s.to_string_lossy())
                                .unwrap_or_default(),
                        );
                        let identity = TrackIdentity::from_fields(
                            &state.source_id,
                            &updated.0,
                            &updated.1,
                            &updated.2,
                        );
                        track_changed = track_identity.as_ref() != Some(&identity);
                        if track_changed {
                            track_gen = track_gen.wrapping_add(1).max(1);
                            artwork = None;
                            deadlines.artwork_retry = None;
                            deadlines.skip_reconcile = None;
                            stale_timeline = last_timeline.map(|old| (old, super::clock_ms()));
                            state.on_timeline_changed(0, 0);
                            state.position_updated_ms = Some(super::clock_ms());
                            let at = Instant::now();
                            state.thumbnail = artwork_tracker.on_track_changed(
                                track_identity.as_ref(),
                                &identity,
                                &mut artwork_cache,
                            );
                            seeking = None;
                            deadlines.timeline_retry = None;
                            observation = crate::activity::MediaObservation {
                                seek_result: None,
                                generation: track_gen,
                                session_gen,
                                requested,
                                metadata: Some(at),
                                thumbnail_request: None,
                                thumbnail_ready: state.thumbnail.as_ref().map(|_| at),
                            };
                        }
                        track_identity = Some(identity.clone());
                        state.on_media_properties_changed(updated.0, updated.1, updated.2);
                        if state.playback_type != PlaybackType::Video {
                            if state.thumbnail.is_none() {
                                observation
                                    .thumbnail_request
                                    .get_or_insert_with(Instant::now);
                            }
                            let skip_hash = artwork_tracker.skip_decode_hash();
                            artwork = Some((
                                track_gen,
                                identity,
                                from_retry && !track_changed,
                                Box::pin(thumbnail(props, skip_hash)),
                            ));
                        }
                    } else {
                        tracing::debug!(target: "yapfast_media", "SMTC metadata unavailable");
                    }
                }
                // Resolve simultaneous track notifications before starting a queued seek.
                let mut seek_completed = false;
                if metadata.is_none()
                    && let Some((id, operation)) = seeking.as_mut()
                    && let Poll::Ready(ok) = operation
                        .as_mut()
                        .poll(&mut Context::from_waker(&async_waker))
                {
                    observation.seek_result = Some((*id, ok));
                    seek_completed = ok;
                    seeking = None;
                }
                let mut timeline_updated = false;
                if !state.title.is_empty()
                    && metadata.is_none()
                    && let Ok(timeline) = session.GetTimelineProperties()
                    && let Ok(position) = timeline.Position()
                {
                    let millis = |time: windows::Foundation::TimeSpan| {
                        (time.Duration / 10_000).max(0) as u64
                    };
                    let revision = timeline.LastUpdatedTime().ok().and_then(|time| {
                        u64::try_from(time.UniversalTime / 10_000)
                            .ok()?
                            .checked_sub(11_644_473_600_000)
                    });
                    let sample = TimelineSample::new(
                        revision,
                        timeline.StartTime().map(millis).unwrap_or(0),
                        timeline.EndTime().map(millis).unwrap_or(0),
                        millis(position),
                    );
                    if stale_timeline.is_none_or(|(old, changed_at)| {
                        sample.belongs_to_next_track_after(old, Some(changed_at))
                    }) {
                        let had_stale_track = stale_timeline.take().is_some();
                        let rebasing = track_changed || had_stale_track;
                        if rebasing || sample.supersedes(last_timeline, super::clock_ms()) {
                            let updated_ms = sample.resolve_updated_ms(
                                last_timeline,
                                had_stale_track,
                                super::clock_ms(),
                            );
                            state.on_timeline_changed(sample.duration, sample.position);
                            state.position_updated_ms = Some(updated_ms);
                            timeline_updated = true;
                            last_timeline = Some(sample);
                        }
                    }
                }
                if timeline_updated {
                    deadlines.timeline_retry = None;
                } else if (events & TIMELINE != 0 || seek_completed)
                    && deadlines.timeline_retry.is_none()
                {
                    deadlines.timeline_retry =
                        Some(received + std::time::Duration::from_millis(100));
                }
                if !was_paused && !state.is_playing && !timeline_updated {
                    state.freeze_playing_position(super::clock_ms());
                } else if was_paused && state.is_playing && !timeline_updated {
                    state.position_updated_ms = Some(super::clock_ms());
                }
                was_paused = !state.is_playing;
                deadlines.repeat_deadline = None;
                if !state.can_repeat
                    && state.can_seek
                    && state.repeat_mode == RepeatMode::One
                    && state.is_playing
                    && state.duration_ms >= 3_000
                {
                    let now_ms = super::clock_ms();
                    let elapsed = state
                        .position_updated_ms
                        .map_or(0, |updated| now_ms.saturating_sub(updated));
                    let est_pos = state.position_ms.saturating_add(elapsed);
                    let trigger_ms = state.duration_ms.saturating_sub(850);
                    let cooled_down = last_repeat_seek
                        .is_none_or(|at| at.elapsed() >= std::time::Duration::from_millis(2_500));
                    if est_pos >= trigger_ms && cooled_down {
                        dispatch_command(session, SmtcCommand::SeekMs(0));
                        state.position_ms = 0;
                        state.position_updated_ms = Some(now_ms);
                        last_timeline = None;
                        last_repeat_seek = Some(Instant::now());
                        deadlines.repeat_deadline = Some(
                            Instant::now()
                                + std::time::Duration::from_millis(trigger_ms.max(2_500)),
                        );
                    } else if est_pos < trigger_ms {
                        let wait_ms = trigger_ms.saturating_sub(est_pos).max(50);
                        deadlines.repeat_deadline =
                            Some(Instant::now() + std::time::Duration::from_millis(wait_ms));
                    }
                }
                let mut next = state.to_media_track();
                if let Some(track) = next.as_mut() {
                    observation.session_gen = session_gen;
                    track.observation = observation.clone();
                }
                if sender.send_if_modified(|track| {
                    if *track == next {
                        return false;
                    }
                    *track = next;
                    true
                }) {
                    let published_at_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    tracing::debug!(target: "yapfast_media", events, paused = was_paused,
                        track_changed, duration_ms = state.duration_ms,
                        position_ms = state.position_ms, elapsed_ms = received.elapsed().as_millis() as u64,
                        published_at_ms, "SMTC state published");
                }
                if let Some((art_gen, art_id, art_from_retry, pending)) = artwork.as_mut()
                    && let Poll::Ready(load) = pending
                        .as_mut()
                        .poll(&mut Context::from_waker(&async_waker))
                {
                    let (art_gen, art_id, art_from_retry) =
                        (*art_gen, art_id.clone(), *art_from_retry);
                    artwork = None;
                    // Discard late artwork completions belonging to an obsolete track generation.
                    if art_gen == track_gen && track_identity.as_ref() == Some(&art_id) {
                        match artwork_tracker.on_loaded(
                            &art_id,
                            art_from_retry,
                            deadlines.artwork_retry.is_some(),
                            load,
                            &mut artwork_cache,
                        ) {
                            ArtworkOutcome::Updated(arc) => {
                                state.thumbnail = Some(arc);
                                observation.thumbnail_ready = Some(Instant::now());
                                deadlines.artwork_retry = None;
                                // Process any pending track change before publishing this result.
                                wake.notify(ASYNC);
                            }
                            ArtworkOutcome::RetryAfter(delay) => {
                                deadlines
                                    .artwork_retry
                                    .get_or_insert_with(|| Instant::now() + delay);
                            }
                            ArtworkOutcome::NoChange => {}
                        }
                    }
                }
            }
            drop(peer_watchers);
        }
        let _ = manager.RemoveCurrentSessionChanged(current_token);
        if let Ok(token) = sessions_token {
            let _ = manager.RemoveSessionsChanged(token);
        }
        result
    }

    async fn thumbnail(props: Properties, skip_hash: Option<u64>) -> ThumbnailLoad {
        let Ok(thumb) = props.Thumbnail() else {
            return ThumbnailLoad::Missing;
        };
        let Ok(op) = thumb.OpenReadAsync() else {
            return ThumbnailLoad::Missing;
        };
        let Ok(stream) = op.await else {
            return ThumbnailLoad::Missing;
        };
        let Some(size) = stream.Size().ok().and_then(|s| u32::try_from(s).ok()) else {
            return ThumbnailLoad::Missing;
        };
        if size == 0 || size > 2 * 1024 * 1024 {
            return ThumbnailLoad::Missing;
        }
        let Ok(input) = stream.GetInputStreamAt(0) else {
            return ThumbnailLoad::Missing;
        };
        let Ok(reader) = DataReader::CreateDataReader(&input) else {
            return ThumbnailLoad::Missing;
        };
        let Ok(load_op) = reader.LoadAsync(size) else {
            return ThumbnailLoad::Missing;
        };
        if load_op.await.ok() != Some(size) {
            return ThumbnailLoad::Missing;
        }
        let mut bytes = vec![0; size as usize];
        if reader.ReadBytes(&mut bytes).is_err() {
            return ThumbnailLoad::Missing;
        }
        let hash = artwork_bytes_hash(&bytes);
        if skip_hash == Some(hash) {
            return ThumbnailLoad::Unchanged(hash);
        }
        match crate::chat::decode_picture(&bytes, 128, 128) {
            Some(picture) => ThumbnailLoad::Decoded { hash, picture },
            None => ThumbnailLoad::Missing,
        }
    }
}

/// Detector implementing `super::MediaDetector`.
#[derive(Clone, Debug)]
pub struct WindowsSmtcDetector {
    receiver: tokio::sync::watch::Receiver<Option<MediaTrack>>,
}

impl WindowsSmtcDetector {
    pub fn new(receiver: tokio::sync::watch::Receiver<Option<MediaTrack>>) -> Self {
        Self { receiver }
    }
}

impl super::MediaDetector for WindowsSmtcDetector {
    fn detect(&mut self) -> Option<MediaTrack> {
        self.receiver.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_source_name_recognition() {
        assert_eq!(clean_source_name("Spotify.exe"), "Spotify");
        assert_eq!(
            clean_source_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(clean_source_name("SoundCloud.exe"), "SoundCloud");
        assert_eq!(
            clean_source_name("C:\\Program Files\\SoundCloud\\SoundCloud.exe"),
            "SoundCloud"
        );
        assert_eq!(clean_source_name("AppleMusic.exe"), "Apple Music");
        assert_eq!(clean_source_name("msedge.exe"), "Edge");
        assert_eq!(clean_source_name("chrome.exe"), "Chrome");
        assert_eq!(clean_source_name("vlc.exe"), "VLC");
        assert_eq!(clean_source_name("unknown_player.exe"), "unknown_player");
        assert_eq!(clean_source_name(""), "Media");
    }

    #[test]
    fn state_machine_lifecycle() {
        let mut state = MediaSessionState::new();
        assert_eq!(state.to_media_track(), None);

        // 1. Session created for SoundCloud
        state.on_session_changed("SoundCloud.exe".into());
        // Title still empty -> None
        assert_eq!(state.to_media_track(), None);

        // 2. Track properties arrive
        state.on_media_properties_changed("Starboy".into(), "The Weeknd".into(), "Starboy".into());
        state.on_playback_info_changed(true);
        state.on_timeline_changed(230_000, 45_000);

        let track = state.to_media_track().expect("track should be active");
        assert_eq!(track.title, "Starboy");
        assert_eq!(track.artist, "The Weeknd");
        assert_eq!(track.album, "Starboy");
        assert!(track.is_playing);
        assert_eq!(track.duration_ms, 230_000);
        assert_eq!(track.position_ms, 45_000);
        assert_eq!(track.source.as_deref(), Some("SoundCloud"));

        // 3. User pauses playback
        state.on_playback_info_changed(false);
        let track = state
            .to_media_track()
            .expect("track still exists when paused");
        assert!(!track.is_playing);

        // 4. Track changes
        state.on_media_properties_changed(
            "Blinding Lights".into(),
            "The Weeknd".into(),
            "After Hours".into(),
        );
        state.on_playback_info_changed(true);
        let track = state.to_media_track().unwrap();
        assert_eq!(track.title, "Blinding Lights");
        assert_eq!(track.album, "After Hours");
        assert!(track.is_playing);

        // 5. Session closed
        state.on_session_closed();
        assert_eq!(state.to_media_track(), None);
    }

    #[cfg(feature = "discord")]
    #[test]
    fn opaque_browser_source_reporting_music_cannot_publish_a_card() {
        let mut state = MediaSessionState::new();
        state.on_session_changed("A12BC34DE56F7890".into());
        state.on_media_properties_changed("Video title".into(), "Channel".into(), "".into());
        state.on_playback_info_changed(true);
        state.playback_type = PlaybackType::Music;
        let mut manager = super::super::ActivityManager::new();
        manager.set_media_track(state.to_media_track());
        assert!(manager.to_discord_activity(1000).is_none());

        state.on_session_changed("com.richardhbtz.soundcloud-rpc".into());
        state.on_media_properties_changed("Song".into(), "Artist".into(), "".into());
        manager.set_media_track(state.to_media_track());
        assert!(manager.to_discord_activity(1000).is_some());
    }

    #[test]
    fn timeline_position_clamped_to_duration() {
        let mut state = MediaSessionState::new();
        state.on_session_changed("Spotify.exe".into());
        state.on_media_properties_changed("Song".into(), "Artist".into(), "Album".into());
        state.on_playback_info_changed(true);
        state.on_timeline_changed(100_000, 150_000); // position exceeds duration
        let track = state.to_media_track().unwrap();
        assert_eq!(track.duration_ms, 100_000);
        assert_eq!(track.position_ms, 100_000);
    }

    #[test]
    fn webview2_session_stays_selected_when_paused_beside_opaque_browser_session() {
        assert_eq!(clean_source_name("msedgewebview2.exe"), "WebView2");
        assert_eq!(clean_source_name("msedge.exe"), "Edge");

        // Reproduces live Windows 11 state: Firefox (`308046B0AF4A39CB`) is `reported` (`CurrentSession`)
        // while `soundcloud-rs.exe` (`msedgewebview2.exe`) is paused at 0:31.
        let candidates = vec![
            SessionCandidate {
                raw_id: "308046B0AF4A39CB".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: true,
                from_webview: false,
            },
            SessionCandidate {
                raw_id: "msedgewebview2.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
                from_webview: true,
            },
        ];
        assert_eq!(pick_preferred_session(&candidates), Some(1));

        // WebView2 requires matching music RPC so unrelated WebView2 audio cannot publish alone.
        let mut state = MediaSessionState::new();
        state.on_session_changed("msedgewebview2.exe".into());
        state.playback_type = PlaybackType::Music;
        state.on_media_properties_changed("Track".into(), "Artist".into(), "".into());
        state.on_playback_info_changed(false);
        state.on_timeline_changed(72_897, 31_680);
        let track = state.to_media_track().unwrap();
        assert_eq!(track.source.as_deref(), Some("WebView2"));
        assert!(track.requires_music_rpc);
    }

    #[test]
    fn resolve_webview_host_identifies_soundcloud_beside_unrelated_webview2_hosts() {
        let processes = vec![
            (100, 1, "explorer.exe".into()),
            (200, 100, "Widgets.exe".into()),
            (201, 200, "msedgewebview2.exe".into()),
            (300, 100, "ms-teams.exe".into()),
            (301, 300, "msedgewebview2.exe".into()),
            (400, 100, "soundcloud-rs.exe".into()),
            (401, 400, "msedgewebview2.exe".into()),
            (402, 401, "msedgewebview2.exe".into()),
        ];
        assert_eq!(
            resolve_webview_host_from_processes(&processes, &[]).as_deref(),
            Some("SoundCloud")
        );
    }

    #[test]
    fn resolve_webview_host_uses_audio_pid_to_disambiguate_multiple_music_hosts() {
        let processes = vec![
            (400, 100, "soundcloud-rs.exe".into()),
            (401, 400, "msedgewebview2.exe".into()),
            (500, 100, "Cider.exe".into()),
            (501, 500, "msedgewebview2.exe".into()),
        ];
        assert_eq!(resolve_webview_host_from_processes(&processes, &[]), None);
        assert_eq!(
            resolve_webview_host_from_processes(&processes, &[401]).as_deref(),
            Some("SoundCloud")
        );
    }

    #[test]
    fn resolve_webview_host_ignores_non_music_webview2_hosts() {
        let processes = vec![
            (200, 100, "Widgets.exe".into()),
            (201, 200, "msedgewebview2.exe".into()),
            (300, 100, "olk.exe".into()),
            (301, 300, "msedgewebview2.exe".into()),
        ];
        assert_eq!(
            resolve_webview_host_from_processes(&processes, &[201, 301]),
            None
        );
    }

    #[test]
    fn trusted_soundcloud_stays_available_when_paused_with_unknown_playback_type() {
        let mut state = MediaSessionState::new();
        state.on_session_changed("SoundCloud".into());
        state.playback_type = PlaybackType::Unknown;
        state.on_media_properties_changed("Midnight City".into(), "M83".into(), "".into());
        state.on_playback_info_changed(false);
        let track = state.to_media_track().unwrap();
        assert_eq!(track.source.as_deref(), Some("SoundCloud"));
        assert!(!track.is_playing);
        assert!(!track.requires_music_rpc);
    }

    #[test]
    fn next_track_accepts_an_early_reset_and_rejects_a_fresh_stamp_at_old_end() {
        let ended = TimelineSample::new(Some(10), 1_000, 94_000, 94_000);
        let stale_end = TimelineSample::new(Some(11), 1_000, 94_000, 94_000);
        assert!(!stale_end.belongs_to_next_track(ended));

        let reset = TimelineSample::new(Some(12), 1_000, 94_000, 1_000);
        assert!(reset.belongs_to_next_track(reset));
        assert_eq!((reset.duration, reset.position), (93_000, 0));
        assert_eq!(
            TimelineSample::new(None, 1_000, 94_000, 11_000).position,
            10_000
        );
        let mid = TimelineSample::new(Some(13), 1_000, 94_000, 50_000);
        assert!(!mid.belongs_to_next_track(mid));
        let echo = TimelineSample::new(Some(14), 1_000, 94_000, 50_100);
        assert!(!echo.belongs_to_next_track(mid));
        assert!(mid.belongs_to_next_track(ended));

        // Same-duration next track arriving with a revision strictly after track_changed is accepted
        // even mid-track, while a stale revision from before track_changed is still rejected.
        let prev = TimelineSample::new(Some(1_000), 0, 180_000, 60_000);
        let stale_before_switch = TimelineSample::new(Some(1_050), 0, 180_000, 60_080);
        assert!(!stale_before_switch.belongs_to_next_track_after(prev, Some(5_000)));
        let fresh_same_duration = TimelineSample::new(Some(5_100), 0, 180_000, 60_200);
        assert!(fresh_same_duration.belongs_to_next_track_after(prev, Some(5_000)));
        let jumped_same_duration = TimelineSample::new(Some(1_050), 0, 180_000, 120_000);
        assert!(jumped_same_duration.belongs_to_next_track_after(prev, Some(5_000)));
    }

    #[test]
    fn media_seek_orders_source_samples_and_projects_both_clocks() {
        let t = 1_800_000_000_000;
        let initial = TimelineSample::new(Some(t), 0, 240_000, 20_000);
        let forward = TimelineSample::new(Some(t + 30), 0, 240_000, 130_000);
        let back = TimelineSample::new(Some(t + 120), 0, 240_000, 35_000);
        assert!(forward.supersedes(Some(initial), t + 40));
        assert!(back.supersedes(Some(forward), t + 140));
        assert!(!forward.supersedes(Some(back), t + 1_500));
        assert!(!back.supersedes(Some(back), t + 1_500));
        let reused = TimelineSample {
            position: 87_000,
            ..back
        };
        assert!(reused.supersedes(Some(back), t + 1_500));
        assert_eq!(
            reused.resolve_updated_ms(Some(back), false, t + 1_500),
            t + 1_500
        );
        assert_eq!(
            back.resolve_updated_ms(Some(forward), false, t + 140),
            t + 120
        );
        for playing in [true, false] {
            let mut old = MediaTrack {
                duration_ms: 240_000,
                position_ms: 20_000,
                position_updated_ms: Some(t),
                is_playing: playing,
                ..Default::default()
            };
            let mut stale = old.clone();
            let first = PendingMediaSeek::new(1, 130_000, &old, None);
            old.position_ms = 130_000;
            let mut last = PendingMediaSeek::new(2, 35_000, &old, Some(first));
            old.position_ms = 35_000;
            stale.observation.seek_result = Some((1, false));
            assert!(!last.reconcile(&old, &mut stale, t + 1_600, true));
            assert_eq!(stale.position_ms, 35_000);
            assert_eq!(stale.position_updated_ms, Some(t));
            let mut paused = stale.clone();
            paused.is_playing = false;
            paused.position_ms = 20_000;
            assert!(!last.reconcile(&stale, &mut paused, t + 1_600, true));
            assert_eq!(paused.position_ms, if playing { 36_600 } else { 35_000 });
            let mut confirmed = stale.clone();
            confirmed.position_ms = if playing { 36_600 } else { 35_000 };
            confirmed.position_updated_ms = Some(t + 1_600);
            assert!(last.reconcile(&stale, &mut confirmed, t + 1_700, true));
            last.restore(&mut old);
            assert_eq!(old.position_ms, 20_000);
        }
    }

    #[test]
    fn mid_track_attach_and_webview2_track_switch_keep_accurate_position() {
        let now = 1_800_000_100_000_u64;
        // WebView2/SoundCloud playing for 29s and 100s reports Position ≈ 11ms with LastUpdatedTime at track start.
        let at_29s = TimelineSample::new(Some(now - 29_000), 0, 136_713, 11);
        assert_eq!(at_29s.resolve_updated_ms(None, false, now), now - 29_000);

        let at_100s = TimelineSample::new(Some(now - 100_021), 0, 136_713, 11);
        assert_eq!(at_100s.resolve_updated_ms(None, false, now), now - 100_021);

        // Out-of-range ancient or future revisions fall back to `now`, while tiny future jitter clamps to `now`.
        let ancient = TimelineSample::new(Some(now - 300_000), 0, 136_713, 11);
        assert_eq!(ancient.resolve_updated_ms(None, false, now), now);
        let far_future = TimelineSample::new(Some(now + 5_000), 0, 136_713, 11);
        assert_eq!(far_future.resolve_updated_ms(None, false, now), now);
        let slight_future = TimelineSample::new(Some(now + 200), 0, 136_713, 11);
        assert_eq!(slight_future.resolve_updated_ms(None, false, now), now);

        // Stale WebView2 Track A sample (pos = 11ms from 40s ago) must NOT pass as Track B's timeline.
        let track_a = TimelineSample::new(Some(now - 40_000), 0, 136_713, 11);
        assert!(!track_a.belongs_to_next_track_after(track_a, Some(now)));
        // Track B timeline arriving 150ms before metadata is accepted and retains its exact stamp.
        let track_b_early = TimelineSample::new(Some(now - 150), 0, 136_713, 14);
        assert!(track_b_early.belongs_to_next_track_after(track_b_early, Some(now)));
        assert_eq!(
            track_b_early.resolve_updated_ms(Some(track_b_early), true, now),
            now - 150
        );
        // Track B timeline arriving 80ms after metadata is accepted and anchored at its revision.
        let track_b_after = TimelineSample::new(Some(now + 80), 0, 136_713, 14);
        assert!(track_b_after.belongs_to_next_track_after(track_a, Some(now)));
        assert_eq!(
            track_b_after.resolve_updated_ms(Some(track_a), true, now + 85),
            now + 80
        );

        // Pausing before TimelinePropertiesChanged freezes the projected elapsed position instead of 0:00.
        let mut state = MediaSessionState::new();
        state.on_timeline_changed(136_713, 11);
        state.position_updated_ms = Some(now - 29_000);
        state.freeze_playing_position(now);
        assert_eq!(state.position_ms, 29_011);
        assert_eq!(state.position_updated_ms, Some(now));
    }

    #[test]
    fn format_media_time_formats_minutes_and_hours() {
        assert_eq!(format_media_time(0), "0:00");
        assert_eq!(format_media_time(9_000), "0:09");
        assert_eq!(format_media_time(65_000), "1:05");
        assert_eq!(format_media_time(3_661_000), "1:01:01");
    }

    #[test]
    fn seek_position_ms_clamps_and_handles_zero_duration() {
        assert_eq!(seek_position_ms(0, 0.5), None);
        assert_eq!(seek_position_ms(200_000, f32::NAN), None);
        assert_eq!(seek_position_ms(200_000, -0.25), Some(0));
        assert_eq!(seek_position_ms(200_000, 0.5), Some(100_000));
        assert_eq!(seek_position_ms(200_000, 1.5), Some(200_000));
    }

    #[test]
    fn smtc_controller_channel_is_bounded_and_preserves_order() {
        let (controller, receiver) = SmtcController::channel();
        assert!(controller.send(SmtcCommand::Previous));
        assert!(controller.send(SmtcCommand::TogglePlayPause));
        assert!(controller.send(SmtcCommand::Next));
        assert!(controller.send(SmtcCommand::SeekMs(42_000)));
        assert_eq!(receiver.try_recv(), Ok(SmtcCommand::Previous));
        assert_eq!(receiver.try_recv(), Ok(SmtcCommand::TogglePlayPause));
        assert_eq!(receiver.try_recv(), Ok(SmtcCommand::Next));
        assert_eq!(receiver.try_recv(), Ok(SmtcCommand::SeekMs(42_000)));

        for i in 0..16 {
            assert!(controller.send(SmtcCommand::SeekMs(i)));
        }
        assert!(!controller.send(SmtcCommand::Next));
        for i in 0..16 {
            assert_eq!(receiver.try_recv(), Ok(SmtcCommand::SeekMs(i)));
        }
        assert!(receiver.try_recv().is_err());
    }

    #[cfg(windows)]
    #[test]
    fn soundcloud_bridge_protocol_and_grace_window_work() {
        use std::time::{Duration, Instant};

        assert_eq!(
            winrt::parse_bridge_state_line(br#"{"type":"state","repeat":"one","shuffle":true}"#),
            Some((RepeatMode::One, true))
        );
        assert_eq!(
            winrt::parse_bridge_state_line(br#"{"type":"state","repeat":"all","shuffle":false}"#),
            Some((RepeatMode::All, false))
        );
        assert_eq!(
            winrt::parse_bridge_state_line(
                br#"{"type":"state","repeat":"invalid","shuffle":false}"#
            ),
            None
        );

        let cmd = winrt::encode_bridge_command(SmtcCommand::SetRepeat(RepeatMode::One)).unwrap();
        assert!(cmd.ends_with(b"\n"));
        let parsed: serde_json::Value = serde_json::from_slice(&cmd).unwrap();
        assert_eq!(parsed["cmd"], "set_repeat");
        assert_eq!(parsed["mode"], "one");

        let shuf = winrt::encode_bridge_command(SmtcCommand::SetShuffle(true)).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&shuf).unwrap();
        assert_eq!(parsed["cmd"], "set_shuffle");
        assert_eq!(parsed["active"], true);
        assert!(winrt::encode_bridge_command(SmtcCommand::Next).is_none());

        // Grace window prevents stale native/bridge events from reverting a freshly clicked mode,
        // clears immediately upon confirmation, and reconciles after deadline expiry.
        let t0 = Instant::now();
        let mut local = RepeatMode::One;
        let mut grace = Some((RepeatMode::One, t0 + Duration::from_millis(800)));
        assert_eq!(
            winrt::resolve_mode_with_grace(
                Some(RepeatMode::Off),
                &mut local,
                &mut grace,
                t0 + Duration::from_millis(50),
            ),
            RepeatMode::One
        );
        assert!(grace.is_some());
        assert_eq!(
            winrt::resolve_mode_with_grace(
                Some(RepeatMode::One),
                &mut local,
                &mut grace,
                t0 + Duration::from_millis(120),
            ),
            RepeatMode::One
        );
        assert!(grace.is_none());
        // External change in SoundCloud now reflects immediately.
        assert_eq!(
            winrt::resolve_mode_with_grace(
                Some(RepeatMode::All),
                &mut local,
                &mut grace,
                t0 + Duration::from_millis(200),
            ),
            RepeatMode::All
        );
        // Unconfirmed target reconciles once grace expires.
        grace = Some((RepeatMode::Off, t0 + Duration::from_millis(1_000)));
        assert_eq!(
            winrt::resolve_mode_with_grace(
                Some(RepeatMode::All),
                &mut local,
                &mut grace,
                t0 + Duration::from_millis(1_100),
            ),
            RepeatMode::All
        );
        assert!(grace.is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn webview_host_cache_avoids_repeated_resolutions_for_unchanged_sessions() {
        use std::time::{Duration, Instant};

        let mut cache = winrt::WebViewHostCache::default();
        let t0 = Instant::now();
        let ids = vec!["msedgewebview2.exe".to_owned(), "firefox.exe".to_owned()];
        let mut calls = 0;

        let first = cache.resolve(&ids, t0, false, || {
            calls += 1;
            Some("soundcloud-rs.exe".to_owned())
        });
        assert_eq!(first.as_deref(), Some("soundcloud-rs.exe"));
        assert_eq!(calls, 1);

        // Background peer events with the same session list must reuse the cached host.
        for ms in [10, 50, 500, 5_000] {
            let next = cache.resolve(&ids, t0 + Duration::from_millis(ms), false, || {
                calls += 1;
                Some("other.exe".to_owned())
            });
            assert_eq!(next.as_deref(), Some("soundcloud-rs.exe"));
        }
        assert_eq!(calls, 1);

        // Changing the session list triggers a fresh resolution.
        let ids2 = vec!["msedgewebview2.exe".to_owned()];
        let changed = cache.resolve(&ids2, t0 + Duration::from_secs(6), false, || {
            calls += 1;
            Some("soundcloud-rs.exe".to_owned())
        });
        assert_eq!(changed.as_deref(), Some("soundcloud-rs.exe"));
        assert_eq!(calls, 2);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn soundcloud_bridge_discards_failed_cmd_and_backs_off_on_write_error() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::io::AsyncReadExt;
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = format!(r"\\.\pipe\yapfast-sc-bridge-test-{}", std::process::id());
        let shared = Arc::new(std::sync::Mutex::new(winrt::BridgeShared::new(1)));
        let cmd_notify = Arc::new(tokio::sync::Notify::new());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let wake = winrt::Wake::for_test();

        let first_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        let client_task = tokio::spawn(winrt::run_bridge_for_test_with_first_write_fail(
            pipe_name.clone(),
            Arc::clone(&shared),
            Arc::clone(&cmd_notify),
            shutdown_rx,
            wake,
        ));

        first_server.connect().await.unwrap();
        let wait_connected = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_connected {
            if shared.lock().unwrap().snapshot.connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(shared.lock().unwrap().snapshot.connected);

        // Enqueue a command on the active connection whose write fails -> bridge
        // disconnects, discards the uncertain command (no stale replay), and backs off.
        let accepted = shared
            .lock()
            .unwrap()
            .try_enqueue(SmtcCommand::SetShuffle(true), 1);
        assert!(accepted);
        cmd_notify.notify_one();

        let started = Instant::now();
        let wait_disc = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_disc {
            if !shared.lock().unwrap().snapshot.connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!shared.lock().unwrap().snapshot.connected);
        assert_eq!(shared.lock().unwrap().queue.len(), 0);
        drop(first_server);

        let second_server = ServerOptions::new().create(&pipe_name).unwrap();
        second_server.connect().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(1500),
            "bridge must back off after write failure instead of tight-looping"
        );
        // Verify no stale command from connection 1 is replayed on connection 2.
        let mut probe = [0u8; 64];
        let mut reader = second_server;
        let stale = tokio::time::timeout(Duration::from_millis(120), reader.read(&mut probe)).await;
        assert!(
            stale.is_err(),
            "obsolete command from dead connection must not replay after reconnect"
        );

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn resolve_authoritative_modes_prefers_bridge_and_picks_up_readonly_native_state() {
        let mut shuf_seen = false;
        let mut rep_seen = false;

        // Bridge state wins immediately on startup (e.g. SoundCloud has both shuffle and repeat active).
        let bridge = winrt::BridgeSnapshot {
            connected: true,
            has_state: true,
            repeat: RepeatMode::All,
            shuffle: true,
        };
        assert_eq!(
            winrt::resolve_authoritative_modes(
                bridge,
                false,
                false,
                None,
                None,
                &mut shuf_seen,
                &mut rep_seen,
            ),
            (Some(true), Some(RepeatMode::All))
        );

        // Read-only native SMTC player reports active shuffle/repeat even when controls are disabled.
        let no_bridge = winrt::BridgeSnapshot::default();
        assert_eq!(
            winrt::resolve_authoritative_modes(
                no_bridge,
                false,
                false,
                Some(true),
                Some(RepeatMode::One),
                &mut shuf_seen,
                &mut rep_seen,
            ),
            (Some(true), Some(RepeatMode::One))
        );
        // Once seen active, turning them back off natively is still reflected.
        assert_eq!(
            winrt::resolve_authoritative_modes(
                no_bridge,
                false,
                false,
                Some(false),
                Some(RepeatMode::Off),
                &mut shuf_seen,
                &mut rep_seen,
            ),
            (Some(false), Some(RepeatMode::Off))
        );

        // Fresh non-supporting session (never active, controls disabled) yields None so local toggles stay intact.
        shuf_seen = false;
        rep_seen = false;
        assert_eq!(
            winrt::resolve_authoritative_modes(
                no_bridge,
                false,
                false,
                Some(false),
                Some(RepeatMode::Off),
                &mut shuf_seen,
                &mut rep_seen,
            ),
            (None, None)
        );
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn soundcloud_bridge_preserves_simultaneous_shuffle_and_repeat_commands() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::io::AsyncReadExt;
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = format!(
            r"\\.\pipe\yapfast-sc-bridge-multi-test-{}",
            std::process::id()
        );
        let shared = Arc::new(std::sync::Mutex::new(winrt::BridgeShared::new(1)));
        let cmd_notify = Arc::new(tokio::sync::Notify::new());
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let wake = winrt::Wake::for_test();

        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        let client_task = tokio::spawn(winrt::run_bridge_for_test(
            pipe_name.clone(),
            Arc::clone(&shared),
            Arc::clone(&cmd_notify),
            shutdown_rx,
            wake,
        ));

        server.connect().await.unwrap();
        let wait_connected = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_connected {
            if shared.lock().unwrap().snapshot.connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(shared.lock().unwrap().snapshot.connected);

        {
            let mut st = shared.lock().unwrap();
            assert!(st.try_enqueue(SmtcCommand::SetShuffle(false), 1));
            // Rapid shuffle toggles coalesce while preserving simultaneous repeat.
            assert!(st.try_enqueue(SmtcCommand::SetShuffle(true), 1));
            assert!(st.try_enqueue(SmtcCommand::SetRepeat(RepeatMode::All), 1));
        }
        cmd_notify.notify_one();

        let shuf = winrt::encode_bridge_command(SmtcCommand::SetShuffle(true)).unwrap();
        let rep = winrt::encode_bridge_command(SmtcCommand::SetRepeat(RepeatMode::All)).unwrap();
        let mut expected = shuf;
        expected.extend_from_slice(&rep);
        let mut received = vec![0u8; expected.len()];
        let mut reader = server;
        tokio::time::timeout(Duration::from_secs(2), reader.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, expected);

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn mode_deadlines_consume_once_preserve_active_and_idle_cleanly() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        // Expired shuffle grace during inactive playback is consumed once; no loop spin.
        let mut deadlines = winrt::ModeDeadlines {
            shuffle_grace: Some((true, t0 + Duration::from_millis(800))),
            ..Default::default()
        };
        let (ev1, gap1) = deadlines.poll(t0 + Duration::from_millis(900));
        assert_ne!(ev1, 0);
        assert!(!gap1);
        assert!(deadlines.shuffle_grace.is_none());
        // Next iteration (after inactive early `continue`) sees zero events and idles.
        let (ev2, _) = deadlines.poll(t0 + Duration::from_millis(901));
        assert_eq!(ev2, 0);
        assert!(deadlines.next_wake().is_none());

        // Expired repeat grace during video playback is consumed once; no loop spin.
        deadlines.repeat_grace = Some((RepeatMode::One, t0 + Duration::from_millis(500)));
        let (ev3, _) = deadlines.poll(t0 + Duration::from_millis(600));
        assert_ne!(ev3, 0);
        assert_eq!(deadlines.poll(t0 + Duration::from_millis(601)).0, 0);
        assert!(deadlines.next_wake().is_none());

        // Both deadlines active with different expiry times: earlier consumed, later kept.
        let d_shuf = t0 + Duration::from_millis(400);
        let d_rep = t0 + Duration::from_millis(1200);
        deadlines.shuffle_grace = Some((true, d_shuf));
        deadlines.repeat_grace = Some((RepeatMode::All, d_rep));
        assert_eq!(deadlines.next_wake(), Some(d_shuf));
        let (ev4, _) = deadlines.poll(t0 + Duration::from_millis(500));
        assert_ne!(ev4, 0);
        assert!(deadlines.shuffle_grace.is_none());
        assert_eq!(deadlines.repeat_grace, Some((RepeatMode::All, d_rep)));
        assert_eq!(deadlines.next_wake(), Some(d_rep));

        // Session closed while a deadline is pending clears obsolete deadlines and idles.
        deadlines.clear_playback_deadlines();
        assert!(deadlines.next_wake().is_none());

        // SoundCloud gap fires once on expiry and leaves no lingering deadline.
        deadlines.soundcloud_gap = Some(t0 + Duration::from_millis(40));
        assert_eq!(deadlines.poll(t0 + Duration::from_millis(20)), (0, false));
        let (ev_gap, expired_gap) = deadlines.poll(t0 + Duration::from_millis(45));
        assert_ne!(ev_gap, 0);
        assert!(expired_gap);
        assert!(deadlines.soundcloud_gap.is_none());
        assert!(deadlines.next_wake().is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn bridge_command_queue_enforces_transport_ownership_generations_and_ordering() {
        let mut shared = winrt::BridgeShared::new(1);

        // Disconnected before submission -> rejected without queuing (WinRT takes ownership).
        assert!(!shared.try_enqueue(SmtcCommand::SetShuffle(true), 1));
        assert_eq!(shared.queue.len(), 0);

        // Connected -> accepted once with current connection & session generation.
        let conn1 = shared.on_connected();
        assert!(shared.try_enqueue(SmtcCommand::SetShuffle(true), 1));
        assert!(shared.try_enqueue(SmtcCommand::SetShuffle(false), 1));
        assert!(shared.try_enqueue(SmtcCommand::SetRepeat(RepeatMode::One), 1));
        // Rapid shuffle toggles coalesced into one item while repeat remained separate.
        assert_eq!(shared.queue.len(), 2);

        // Non-idempotent commands preserve strict FIFO order and are never coalesced.
        shared.queue.push(winrt::QueuedBridgeCmd {
            kind: winrt::BridgeCmdKind::Next,
            payload: b"next1".to_vec(),
            connection_gen: conn1,
            session_gen: 1,
        });
        shared.queue.push(winrt::QueuedBridgeCmd {
            kind: winrt::BridgeCmdKind::Previous,
            payload: b"prev1".to_vec(),
            connection_gen: conn1,
            session_gen: 1,
        });
        shared.queue.push(winrt::QueuedBridgeCmd {
            kind: winrt::BridgeCmdKind::Next,
            payload: b"next2".to_vec(),
            connection_gen: conn1,
            session_gen: 1,
        });
        assert_eq!(shared.queue.len(), 5);
        assert_eq!(
            shared.queue.pop_valid(conn1, 1).unwrap().payload,
            winrt::encode_bridge_command(SmtcCommand::SetShuffle(false)).unwrap()
        );
        assert_eq!(
            shared.queue.pop_valid(conn1, 1).unwrap().payload,
            winrt::encode_bridge_command(SmtcCommand::SetRepeat(RepeatMode::One)).unwrap()
        );
        assert_eq!(shared.queue.pop_valid(conn1, 1).unwrap().payload, b"next1");
        assert_eq!(shared.queue.pop_valid(conn1, 1).unwrap().payload, b"prev1");
        assert_eq!(shared.queue.pop_valid(conn1, 1).unwrap().payload, b"next2");
        for n in 0..16 {
            assert!(shared.queue.push(winrt::QueuedBridgeCmd {
                kind: winrt::BridgeCmdKind::Next,
                payload: vec![n],
                connection_gen: conn1,
                session_gen: 1
            }));
        }
        assert!(!shared.try_enqueue(SmtcCommand::SetShuffle(true), 1));
        for n in 0..16 {
            assert_eq!(shared.queue.pop_valid(conn1, 1).unwrap().payload, [n]);
        }

        // Player / session switch discards commands from old session generation.
        assert!(shared.try_enqueue(SmtcCommand::SetShuffle(true), 1));
        assert_eq!(shared.queue.len(), 1);
        shared.set_session_gen(2);
        assert_eq!(shared.queue.len(), 0);
        // Stale caller submitting with old session_gen=1 is rejected.
        assert!(!shared.try_enqueue(SmtcCommand::SetRepeat(RepeatMode::All), 1));
        assert!(shared.try_enqueue(SmtcCommand::SetRepeat(RepeatMode::All), 2));
        assert_eq!(shared.queue.len(), 1);

        // Reconnect clears stale commands from previous connection generation.
        let conn2 = shared.on_connected();
        assert_ne!(conn1, conn2);
        assert_eq!(shared.queue.len(), 0);
    }

    #[test]
    fn track_identity_distinguishes_artists_albums_and_players_while_unifying_soundcloud_family() {
        let sc = TrackIdentity::from_fields("soundcloud-rs.exe", "Intro", "Artist A", "Album 1");
        let wv = TrackIdentity::from_fields("msedgewebview2.exe", "Intro", "Artist A", "Album 1");
        let diff_artist =
            TrackIdentity::from_fields("soundcloud-rs.exe", "Intro", "Artist B", "Album 1");
        let diff_album =
            TrackIdentity::from_fields("soundcloud-rs.exe", "Intro", "Artist A", "Album 2");
        let diff_player = TrackIdentity::from_fields("Spotify.exe", "Intro", "Artist A", "Album 1");

        assert_eq!(sc, wv);
        assert_ne!(sc, diff_artist);
        assert_ne!(sc, diff_album);
        assert_ne!(sc, diff_player);
    }

    #[test]
    fn artwork_cache_enforces_entry_and_byte_limits_with_lru_eviction() {
        let mut cache = ArtworkCache::default();
        let make_pic = |w: u32, h: u32, tag: u8| {
            std::sync::Arc::new(crate::chat::Picture {
                width: w,
                height: h,
                rgba: crate::chat::Pixels::new(w, h, vec![tag; (w * h * 4) as usize]),
                animation: None,
            })
        };
        let key = |idx: usize| {
            TrackIdentity::from_fields("Spotify.exe", &format!("Song {idx}"), "Artist", "Album")
        };

        // Insert 20 small entries -> capped at MAX_ENTRIES (16), oldest 4 evicted.
        for i in 0..20 {
            cache.insert(key(i), make_pic(64, 64, i as u8));
        }
        assert_eq!(cache.len(), ArtworkCache::MAX_ENTRIES);
        assert!(cache.get(&key(0)).is_none());
        assert!(cache.get(&key(4)).is_some()); // promotes 4 to MRU

        // Inserting one more evicts 5 (now LRU), preserving promoted 4.
        cache.insert(key(20), make_pic(64, 64, 20));
        assert!(cache.get(&key(4)).is_some());
        assert!(cache.get(&key(5)).is_none());

        // Oversized single entry (> 1 MiB) is skipped without corrupting cache.
        let oversized = make_pic(600, 600, 99);
        cache.insert(key(99), oversized);
        assert!(cache.get(&key(99)).is_none());
        assert!(cache.total_bytes() <= ArtworkCache::MAX_BYTES);
    }

    #[test]
    fn preferred_player_selection_outranks_auto_and_falls_back_cleanly() {
        let candidates = vec![
            SessionCandidate {
                raw_id: "Spotify.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: true,
                from_webview: false,
            },
            SessionCandidate {
                raw_id: "AppleMusic.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
                from_webview: false,
            },
        ];
        // Auto chooses reported trusted session (Spotify).
        assert_eq!(pick_preferred_session_with_pref(&candidates, None), Some(0));
        assert_eq!(
            pick_preferred_session_with_pref(&candidates, Some("auto")),
            Some(0)
        );
        // Preferred Apple Music overrides Spotify.
        assert_eq!(
            pick_preferred_session_with_pref(&candidates, Some("Apple Music")),
            Some(1)
        );
        // Inactive preferred player falls back cleanly to Spotify.
        assert_eq!(
            pick_preferred_session_with_pref(&candidates, Some("SoundCloud")),
            Some(0)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn skip_reconcile_and_artwork_retry_deadlines_are_bounded_and_cancellable() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut deadlines = winrt::ModeDeadlines::default();
        deadlines.timeline_retry = Some(t0 + Duration::from_millis(100));
        assert_eq!(deadlines.poll(t0 + Duration::from_millis(99)), (0, false));
        assert_ne!(deadlines.poll(t0 + Duration::from_millis(100)).0, 0);
        assert!(deadlines.next_wake().is_none());
        deadlines.arm_skip_reconcile(t0);

        // Stage 1 fires at 250ms and arms stage 2 at +650ms (900ms total).
        assert_eq!(deadlines.poll(t0 + Duration::from_millis(200)), (0, false));
        let (ev1, _) = deadlines.poll(t0 + Duration::from_millis(260));
        assert_ne!(ev1, 0);
        assert!(deadlines.skip_reconcile.is_some());

        // Stage 2 fires once at ~910ms and disarms permanently.
        assert_eq!(deadlines.poll(t0 + Duration::from_millis(850)), (0, false));
        let (ev2, _) = deadlines.poll(t0 + Duration::from_millis(920));
        assert_ne!(ev2, 0);
        assert!(deadlines.skip_reconcile.is_none());
        assert!(deadlines.next_wake().is_none());

        // Artwork retry fires once and disarms.
        deadlines.artwork_retry = Some(t0 + Duration::from_millis(1200));
        let (ev_art, _) = deadlines.poll(t0 + Duration::from_millis(1250));
        assert_ne!(ev_art, 0);
        assert!(deadlines.artwork_retry.is_none());
        assert!(deadlines.next_wake().is_none());
    }

    fn test_picture(tag: u8) -> crate::chat::Picture {
        crate::chat::Picture {
            width: 4,
            height: 4,
            rgba: crate::chat::Pixels::new(4, 4, vec![tag; 4 * 4 * 4]),
            animation: None,
        }
    }

    #[test]
    fn two_phase_skip_replaces_stale_previous_cover_and_never_poisons_cache() {
        let mut cache = ArtworkCache::default();
        let mut tracker = ArtworkTracker::default();
        let track_a = TrackIdentity::from_fields("soundcloud-rs.exe", "Track A", "Artist A", "");
        let track_b = TrackIdentity::from_fields("soundcloud-rs.exe", "Track B", "Artist B", "");
        let track_c = TrackIdentity::from_fields("soundcloud-rs.exe", "Track C", "Artist C", "");
        let hash_a = artwork_bytes_hash(b"cover-a");
        let hash_b = artwork_bytes_hash(b"cover-b");
        let hash_c = artwork_bytes_hash(b"cover-c");

        // Initial Track A loads cover A.
        assert!(
            tracker
                .on_track_changed(None, &track_a, &mut cache)
                .is_none()
        );
        let ArtworkOutcome::Updated(pic_a) = tracker.on_loaded(
            &track_a,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_a,
                picture: test_picture(1),
            },
            &mut cache,
        ) else {
            panic!("expected Track A cover to apply immediately");
        };
        assert_eq!(pic_a.rgba[0], 1);

        // Skip A -> B: WebView2 emits MediaPropertiesChanged #1 with Track A's stale cover.
        assert!(
            tracker
                .on_track_changed(Some(&track_a), &track_b, &mut cache)
                .is_none()
        );
        let outcome = tracker.on_loaded(
            &track_b,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_a,
                picture: test_picture(1),
            },
            &mut cache,
        );
        assert!(matches!(outcome, ArtworkOutcome::RetryAfter(_)));
        assert!(cache.get(&track_b).is_none());

        // An extra metadata ping before the retry deadline still carrying cover A must not commit it.
        assert_eq!(tracker.skip_decode_hash(), Some(hash_a));
        let extra = tracker.on_loaded(
            &track_b,
            false,
            true,
            ThumbnailLoad::Unchanged(hash_a),
            &mut cache,
        );
        assert!(matches!(extra, ArtworkOutcome::NoChange));

        // MediaPropertiesChanged #2 arrives with Track B's real cover -> accepted & cached.
        let ArtworkOutcome::Updated(pic_b) = tracker.on_loaded(
            &track_b,
            false,
            true,
            ThumbnailLoad::Decoded {
                hash: hash_b,
                picture: test_picture(2),
            },
            &mut cache,
        ) else {
            panic!("expected Track B real cover to replace deferred stale cover");
        };
        assert_eq!(pic_b.rgba[0], 2);

        // Skip B -> C: MediaPropertiesChanged #1 carries Track B's cover, #2 carries Track C's cover.
        assert!(
            tracker
                .on_track_changed(Some(&track_b), &track_c, &mut cache)
                .is_none()
        );
        assert!(matches!(
            tracker.on_loaded(
                &track_c,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_b,
                    picture: test_picture(2),
                },
                &mut cache,
            ),
            ArtworkOutcome::RetryAfter(_)
        ));
        let ArtworkOutcome::Updated(pic_c) = tracker.on_loaded(
            &track_c,
            false,
            true,
            ThumbnailLoad::Decoded {
                hash: hash_c,
                picture: test_picture(3),
            },
            &mut cache,
        ) else {
            panic!("expected Track C real cover to apply");
        };
        assert_eq!(pic_c.rgba[0], 3);

        // Revisiting Track B hits the unpoisoned cache immediately and ignores Track C's stale cover.
        let cached_b = tracker
            .on_track_changed(Some(&track_c), &track_b, &mut cache)
            .expect("Track B should be cached with its real cover");
        assert_eq!(cached_b.rgba[0], 2);
        assert!(matches!(
            tracker.on_loaded(
                &track_b,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_c,
                    picture: test_picture(3),
                },
                &mut cache,
            ),
            ArtworkOutcome::NoChange
        ));
        assert_eq!(tracker.skip_decode_hash(), Some(hash_b));
        assert!(matches!(
            tracker.on_loaded(
                &track_b,
                false,
                false,
                ThumbnailLoad::Unchanged(hash_b),
                &mut cache,
            ),
            ArtworkOutcome::NoChange
        ));
    }

    #[test]
    fn rapid_double_skip_and_slow_network_late_cover_update() {
        let mut cache = ArtworkCache::default();
        let mut tracker = ArtworkTracker::default();
        let track_a = TrackIdentity::from_fields("soundcloud-rs.exe", "Track A", "Artist A", "");
        let track_b = TrackIdentity::from_fields("soundcloud-rs.exe", "Track B", "Artist B", "");
        let track_c = TrackIdentity::from_fields("soundcloud-rs.exe", "Track C", "Artist C", "");
        let hash_a = artwork_bytes_hash(b"cover-a");
        let hash_c = artwork_bytes_hash(b"cover-c");

        tracker.on_track_changed(None, &track_a, &mut cache);
        assert!(matches!(
            tracker.on_loaded(
                &track_a,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_a,
                    picture: test_picture(1),
                },
                &mut cache,
            ),
            ArtworkOutcome::Updated(_)
        ));

        // Skip A -> B (stale cover A arrives and is deferred), then skip B -> C before B finishes.
        tracker.on_track_changed(Some(&track_a), &track_b, &mut cache);
        assert!(matches!(
            tracker.on_loaded(
                &track_b,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_a,
                    picture: test_picture(1),
                },
                &mut cache,
            ),
            ArtworkOutcome::RetryAfter(_)
        ));
        tracker.on_track_changed(Some(&track_b), &track_c, &mut cache);

        // C still recognizes cover A as stale, confirms across 2 retries, then displays fallback without caching.
        assert!(matches!(
            tracker.on_loaded(
                &track_c,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_a,
                    picture: test_picture(1),
                },
                &mut cache,
            ),
            ArtworkOutcome::RetryAfter(_)
        ));
        assert!(matches!(
            tracker.on_loaded(
                &track_c,
                true,
                false,
                ThumbnailLoad::Unchanged(hash_a),
                &mut cache,
            ),
            ArtworkOutcome::RetryAfter(_)
        ));
        let ArtworkOutcome::Updated(fallback) = tracker.on_loaded(
            &track_c,
            true,
            false,
            ThumbnailLoad::Unchanged(hash_a),
            &mut cache,
        ) else {
            panic!("expected confirmed shared cover fallback after retries");
        };
        assert_eq!(fallback.rgba[0], 1);
        assert!(cache.get(&track_c).is_none());

        // A late real cover (e.g. slow CDN) still replaces the fallback and enters the cache.
        let ArtworkOutcome::Updated(late_c) = tracker.on_loaded(
            &track_c,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_c,
                picture: test_picture(3),
            },
            &mut cache,
        ) else {
            panic!("expected late real cover to replace fallback");
        };
        assert_eq!(late_c.rgba[0], 3);
        assert_eq!(cache.get(&track_c).unwrap().rgba[0], 3);
    }

    #[test]
    fn same_album_shares_cover_immediately_and_still_accepts_override() {
        let mut cache = ArtworkCache::default();
        let mut tracker = ArtworkTracker::default();
        let track_1 = TrackIdentity::from_fields("Spotify.exe", "Intro", "Artist", "Album X");
        let track_2 = TrackIdentity::from_fields("Spotify.exe", "Track 2", "Artist", "Album X");
        let hash_x = artwork_bytes_hash(b"album-x");
        let hash_x2 = artwork_bytes_hash(b"track-2-override");

        tracker.on_track_changed(None, &track_1, &mut cache);
        assert!(matches!(
            tracker.on_loaded(
                &track_1,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_x,
                    picture: test_picture(10),
                },
                &mut cache,
            ),
            ArtworkOutcome::Updated(_)
        ));

        tracker.on_track_changed(Some(&track_1), &track_2, &mut cache);
        let ArtworkOutcome::Updated(shared) = tracker.on_loaded(
            &track_2,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_x,
                picture: test_picture(10),
            },
            &mut cache,
        ) else {
            panic!("same non-empty album should accept shared cover without delay");
        };
        assert_eq!(shared.rgba[0], 10);

        // If a distinct track cover arrives later, it still replaces the shared album cover.
        let ArtworkOutcome::Updated(override_pic) = tracker.on_loaded(
            &track_2,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_x2,
                picture: test_picture(20),
            },
            &mut cache,
        ) else {
            panic!("distinct later cover must replace same-album cover");
        };
        assert_eq!(override_pic.rgba[0], 20);
        assert_eq!(cache.get(&track_2).unwrap().rgba[0], 20);
    }

    #[test]
    fn missing_thumbnail_clears_deferred_stale_cover_and_recovers_later() {
        let mut cache = ArtworkCache::default();
        let mut tracker = ArtworkTracker::default();
        let track_a = TrackIdentity::from_fields("soundcloud-rs.exe", "Track A", "Artist A", "");
        let track_b = TrackIdentity::from_fields("soundcloud-rs.exe", "Track B", "Artist B", "");
        let hash_a = artwork_bytes_hash(b"cover-a");
        let hash_b = artwork_bytes_hash(b"cover-b");

        tracker.on_track_changed(None, &track_a, &mut cache);
        assert!(matches!(
            tracker.on_loaded(
                &track_a,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_a,
                    picture: test_picture(1),
                },
                &mut cache,
            ),
            ArtworkOutcome::Updated(_)
        ));

        tracker.on_track_changed(Some(&track_a), &track_b, &mut cache);
        assert!(matches!(
            tracker.on_loaded(
                &track_b,
                false,
                false,
                ThumbnailLoad::Decoded {
                    hash: hash_a,
                    picture: test_picture(1),
                },
                &mut cache,
            ),
            ArtworkOutcome::RetryAfter(_)
        ));
        // Player clears old cover while fetching new one.
        assert!(matches!(
            tracker.on_loaded(&track_b, true, false, ThumbnailLoad::Missing, &mut cache),
            ArtworkOutcome::RetryAfter(_)
        ));
        assert!(matches!(
            tracker.on_loaded(&track_b, true, false, ThumbnailLoad::Missing, &mut cache),
            ArtworkOutcome::NoChange
        ));
        // Late real cover still applies even after retries stopped.
        let ArtworkOutcome::Updated(pic_b) = tracker.on_loaded(
            &track_b,
            false,
            false,
            ThumbnailLoad::Decoded {
                hash: hash_b,
                picture: test_picture(2),
            },
            &mut cache,
        ) else {
            panic!("late cover must apply even after retries exhausted");
        };
        assert_eq!(pic_b.rgba[0], 2);
    }

    #[test]
    fn soundcloud_native_is_trusted_and_beats_drm_worker_webview2() {
        for raw in [
            "soundcloud-native.exe",
            "SoundCloud-Native.EXE",
            r"C:\soundcloud-native\target\release\soundcloud-native.exe",
            "soundcloud-native!App",
            "soundcloud-native-ui.exe",
            "SoundCloudNative.Desktop.App",
        ] {
            assert_eq!(clean_source_name(raw), "SoundCloud", "raw={raw}");
            assert!(is_trusted_music_source(&clean_source_name(raw)));
            assert!(is_soundcloud_family(raw));
        }

        // MediaSessionState marks soundcloud-native as trusted (no RPC required) even when paused.
        let mut state = MediaSessionState::new();
        state.on_session_changed(
            r"C:\soundcloud-native\target\release\soundcloud-native.exe".into(),
        );
        state.playback_type = PlaybackType::Music;
        state.on_media_properties_changed("Track".into(), "Artist".into(), "SoundCloud".into());
        state.on_playback_info_changed(false);
        let track = state
            .to_media_track()
            .expect("paused native track stays visible");
        assert_eq!(track.source.as_deref(), Some("SoundCloud"));
        assert!(!track.requires_music_rpc);
        assert!(!track.is_playing);

        // Hidden DRM worker WebView2 tree must not resolve to SoundCloud.
        let drm_processes = vec![
            (100, 1, "explorer.exe".into()),
            (500, 100, "soundcloud-native.exe".into()),
            (510, 500, "sc-drm-worker.exe".into()),
            (511, 510, "msedgewebview2.exe".into()),
        ];
        assert_eq!(
            resolve_webview_host_from_processes(&drm_processes, &[511]),
            None
        );
        // Even if WebView2 were spawned directly by soundcloud-native, native SMTC owns the session.
        let direct_webview_processes = vec![
            (500, 100, "soundcloud-native.exe".into()),
            (501, 500, "msedgewebview2.exe".into()),
        ];
        assert_eq!(
            resolve_webview_host_from_processes(&direct_webview_processes, &[501]),
            None
        );

        // Native soundcloud-native.exe must beat concurrent msedgewebview2.exe (even when WebView2 is
        // CurrentSession / `reported = true`, both in auto mode and when SoundCloud is preferred).
        let mut candidates = vec![
            SessionCandidate {
                raw_id: "msedgewebview2.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: true,
                from_webview: true,
            },
            SessionCandidate {
                raw_id: r"C:\soundcloud-native\target\release\soundcloud-native.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
                from_webview: false,
            },
        ];
        // Promotion of WebView2 to SoundCloud is skipped while a direct SoundCloud session is active.
        assert!(!apply_webview_host_resolution(
            &mut candidates,
            0,
            "SoundCloud".into()
        ));
        assert_eq!(pick_preferred_session_with_pref(&candidates, None), Some(1));
        assert_eq!(
            pick_preferred_session_with_pref(&candidates, Some("SoundCloud")),
            Some(1)
        );

        // Even if a WebView2 session was already resolved to SoundCloud, direct native still wins.
        candidates[0].raw_id = "SoundCloud".into();
        candidates[0].from_webview = true;
        assert_eq!(pick_preferred_session_with_pref(&candidates, None), Some(1));
        assert_eq!(
            pick_preferred_session_with_pref(&candidates, Some("SoundCloud")),
            Some(1)
        );

        // Legacy soundcloud-rs.exe (WebView2-only, no native SoundCloud session) still resolves & wins.
        let mut legacy = vec![
            SessionCandidate {
                raw_id: "308046B0AF4A39CB".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: true,
                from_webview: false,
            },
            SessionCandidate {
                raw_id: "msedgewebview2.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
                from_webview: true,
            },
        ];
        assert!(apply_webview_host_resolution(
            &mut legacy,
            1,
            "SoundCloud".into()
        ));
        assert_eq!(legacy[1].raw_id, "SoundCloud");
        assert!(legacy[1].from_webview);
        assert_eq!(pick_preferred_session_with_pref(&legacy, None), Some(1));
    }

    #[test]
    fn preferred_short_keys_and_yandex_aliases_resolve_and_stay_strict() {
        // Short UI keys must match canonical player names (fixes yandex/apple/youtube mismatch).
        for (raw, expected) in [
            ("yandex", Some("Yandex Music")),
            ("Yandex Music", Some("Yandex Music")),
            ("Яндекс\u{00A0}Музыка", Some("Yandex Music")),
            ("яндекс", Some("Yandex Music")),
            ("apple", Some("Apple Music")),
            ("youtube", Some("YouTube Music")),
            ("soundcloud", Some("SoundCloud")),
            ("spotify", Some("Spotify")),
            ("vk", Some("VK Music")),
            ("auto", None),
            ("", None),
            ("chrome", None),
        ] {
            assert_eq!(normalize_preferred_player(raw), expected, "raw={raw}");
        }

        // Data-driven identity matrix across supported players and negative cases.
        for (raw_id, canonical, trusted) in [
            ("Spotify.exe", "Spotify", true),
            (
                "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify",
                "Spotify",
                true,
            ),
            ("ru.yandex.desktop.music", "Yandex Music", true),
            ("ru.yandex.music", "Yandex Music", true),
            (
                "A025C540.Yandex.Music_vfvw9svesycw6!App",
                "Yandex Music",
                true,
            ),
            ("Yandex\u{00A0}Music.exe", "Yandex Music", true),
            ("Яндекс.Музыка.exe", "Yandex Music", true),
            ("SoundCloudNative.Desktop.App", "SoundCloud", true),
            ("com.richardhbtz.soundcloud-rpc", "SoundCloud", true),
            (
                "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App",
                "Apple Music",
                true,
            ),
            ("com.github.th-ch.youtube-music", "YouTube Music", true),
            ("ytmdesktop.exe", "YouTube Music", true),
            ("TIDAL.exe", "TIDAL", true),
            ("tidal-hifi.exe", "TIDAL", true),
            (
                "Deezer.62021768415AF_q7m17pa7q8kq0!Deezer.Music",
                "Deezer",
                true,
            ),
            ("sh.cider.electron", "Cider", true),
            ("VK.Music", "VK Music", true),
            ("вк музыка.exe", "VK Music", true),
            ("MusicBee.exe", "MusicBee", true),
            ("AIMP5.exe", "AIMP", true),
            ("foobar2000.exe", "foobar2000", true),
            // Negative cases: browsers, video players, unknown WebView2, GUIDs stay untrusted.
            ("chrome.exe", "Chrome", false),
            ("msedge.exe", "Edge", false),
            ("308046B0AF4A39CB", "Firefox", false),
            ("vlc.exe", "VLC", false),
            ("msedgewebview2.exe", "WebView2", false),
            ("550e8400-e29b-41d4-a716-446655440000", "Media", false),
            ("UnknownVendor.RandomApp!App", "Media", false),
        ] {
            let cleaned = clean_source_name(raw_id);
            assert_eq!(cleaned, canonical, "raw_id={raw_id}");
            assert_eq!(
                is_trusted_music_source(&cleaned),
                trusted,
                "raw_id={raw_id} cleaned={cleaned}"
            );
        }

        // Competing Spotify + Yandex Music + Chrome video: short key "yandex" picks Yandex,
        // fallback picks Spotify when Yandex disappears, and Chrome Video never wins.
        let competing = vec![
            SessionCandidate {
                raw_id: "Spotify.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: true,
                from_webview: false,
            },
            SessionCandidate {
                raw_id: "chrome.exe".into(),
                active: true,
                playback_type: PlaybackType::Video,
                reported: true,
                from_webview: false,
            },
            SessionCandidate {
                raw_id: "ru.yandex.desktop.music".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
                from_webview: false,
            },
        ];
        assert_eq!(
            pick_preferred_session_with_pref(&competing, Some("yandex")),
            Some(2)
        );
        assert_eq!(
            pick_preferred_session_with_pref(&competing, Some("auto")),
            Some(0)
        );
        let without_yandex = &competing[..2];
        assert_eq!(
            pick_preferred_session_with_pref(without_yandex, Some("yandex")),
            Some(0)
        );
        // Yandex returning reclaims preference immediately.
        assert_eq!(
            pick_preferred_session_with_pref(&competing, Some("yandex")),
            Some(2)
        );

        // WebView2HostCache invalidates on force and TTL expiry.
        let mut cache = winrt::WebViewHostCache::default();
        let t0 = std::time::Instant::now();
        let ids = vec!["msedgewebview2.exe".to_owned()];
        let mut calls = 0usize;
        let first = cache.resolve(&ids, t0, false, || {
            calls += 1;
            Some("Yandex Music".into())
        });
        assert_eq!(first.as_deref(), Some("Yandex Music"));
        assert_eq!(calls, 1);
        let reused = cache.resolve(&ids, t0 + std::time::Duration::from_secs(5), false, || {
            calls += 1;
            Some("SoundCloud".into())
        });
        assert_eq!(reused.as_deref(), Some("Yandex Music"));
        assert_eq!(calls, 1);
        let forced = cache.resolve(&ids, t0 + std::time::Duration::from_secs(6), true, || {
            calls += 1;
            Some("SoundCloud".into())
        });
        assert_eq!(forced.as_deref(), Some("SoundCloud"));
        assert_eq!(calls, 2);
        let expired = cache.resolve(&ids, t0 + std::time::Duration::from_secs(40), false, || {
            calls += 1;
            Some("Yandex Music".into())
        });
        assert_eq!(expired.as_deref(), Some("Yandex Music"));
        assert_eq!(calls, 3);

        // Capability flags propagate and stale session-gen commands are rejected.
        let mut state = MediaSessionState::new();
        state.on_session_changed("ru.yandex.desktop.music".into());
        state.playback_type = PlaybackType::Music;
        state.on_media_properties_changed("Track".into(), "Artist".into(), "Album".into());
        state.can_seek = false;
        state.can_next = false;
        let track = state.to_media_track().unwrap();
        assert!(!track.can_seek && !track.can_next && track.can_play_pause && track.can_previous);

        let (ctrl, rx) = SmtcController::channel();
        ctrl.session_gen
            .store(2, std::sync::atomic::Ordering::Release);
        assert!(!ctrl.send_for_session(1, SmtcCommand::Next));
        assert!(rx.try_recv().is_err());
        assert!(ctrl.send_for_session(2, SmtcCommand::Next));
        assert_eq!(rx.try_recv(), Ok(SmtcCommand::Next));

        // Privacy-safe diagnostics never include titles/paths.
        let diag = winrt::classify_diagnostic(&competing, Some(2));
        assert_eq!(
            diag,
            SmtcDiagnostic::Selected {
                source: "Yandex Music".into()
            }
        );
        let browser_only = vec![SessionCandidate {
            raw_id: "chrome.exe".into(),
            active: true,
            playback_type: PlaybackType::Music,
            reported: true,
            from_webview: false,
        }];
        assert_eq!(
            winrt::classify_diagnostic(&browser_only, Some(0)),
            SmtcDiagnostic::UntrustedSource {
                kind: "browser_or_video"
            }
        );
        assert_eq!(
            winrt::classify_diagnostic(&[], None),
            SmtcDiagnostic::NoSessions
        );
    }
}
