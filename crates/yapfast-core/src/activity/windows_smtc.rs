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

/// Bounded non-blocking handle for sending playback commands to the SMTC worker thread.
#[derive(Clone, Debug)]
pub struct SmtcController {
    sender: std::sync::mpsc::SyncSender<SmtcCommand>,
    #[cfg(windows)]
    wake: Option<winrt::CommandWake>,
}

impl SmtcController {
    /// Creates an unbound controller + receiver pair (used for deterministic tests).
    pub fn channel() -> (Self, std::sync::mpsc::Receiver<SmtcCommand>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(16);
        (
            Self {
                sender,
                #[cfg(windows)]
                wake: None,
            },
            receiver,
        )
    }

    /// Queues `command` and wakes the Windows SMTC thread when running.
    pub fn send(&self, command: SmtcCommand) -> bool {
        let sent = self.sender.try_send(command).is_ok();
        #[cfg(windows)]
        if sent && let Some(wake) = &self.wake {
            wake.wake();
        }
        sent
    }
}

/// Resolves executable identities and Store package families. A browser page title
/// or a music service mentioned in an unrelated path is not an application ID.
pub fn clean_source_name(raw_id: &str) -> String {
    let basename = raw_id.rsplit(['\\', '/']).next().unwrap_or_default().trim();
    let lower = basename.to_lowercase();
    let app = lower.strip_suffix(".exe").unwrap_or(&lower);
    let package = app
        .split_once('!')
        .and_then(|(family, _)| family.rsplit_once('_'));
    let name = match package.map_or(app, |(name, _)| name) {
        "spotify" | "spotifyab.spotifymusic" => "Spotify",
        "soundcloud"
        | "soundcloud-rs"
        | "soundcloud-desktop"
        | "com.richardhbtz.soundcloud-rpc" => "SoundCloud",
        "apple music" | "applemusic" | "appleinc.applemusicwin" => "Apple Music",
        "cider" | "cidercollective.cider" => "Cider",
        "tidal" | "tidalmusicas.tidal" => "TIDAL",
        "deezer" | "deezermusic" | "deezer.62021768415af" => "Deezer",
        "yandex music" | "yandexmusic" | "yandex-music" | "яндекс музыка" => {
            "Yandex Music"
        }
        "youtube music" | "youtube-music" | "youtubemusic" => "YouTube Music",
        "vk music" | "vkmusic" | "vk-music" => "VK Music",
        "foobar2000" => "foobar2000",
        "musicbee" => "MusicBee",
        "aimp" | "aimp3" | "aimp4" => "AIMP",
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
        _ if lower.ends_with(".exe") => &basename[..basename.len() - 4],
        _ => basename,
    };
    name.to_owned()
}

/// State tracking for active media sessions, supporting deterministic event processing and testing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSessionState {
    pub playback_type: PlaybackType,
    pub source_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub is_playing: bool,
    pub shuffle: bool,
    pub repeat_mode: RepeatMode,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub position_updated_ms: Option<u64>,
    pub has_session: bool,
    pub thumbnail: Option<std::sync::Arc<crate::chat::Picture>>,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionCandidate {
    pub raw_id: String,
    pub active: bool,
    pub playback_type: PlaybackType,
    pub reported: bool,
}

/// Picks the preferred SMTC session index from `GetSessions()`.
/// Keeps SoundCloud and embedded WebView2 music players (such as Tauri `soundcloud-rs`)
/// selected across pauses even when Windows promotes a background browser tab to `CurrentSession`.
#[cfg(any(windows, test))]
pub(crate) fn pick_preferred_session(candidates: &[SessionCandidate]) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.active && c.playback_type != PlaybackType::Video)
        .max_by_key(|(idx, c)| {
            let source = clean_source_name(&c.raw_id);
            // A proven music player outranks any ambiguous media session, even when paused.
            // WebView2 may provide a clock for an independently matched local music RPC.
            let rank = if is_trusted_music_source(&source) {
                2
            } else if source == "WebView2" {
                1
            } else {
                0
            };
            (rank, c.reported, std::cmp::Reverse(*idx))
        })
        .map(|(idx, _)| idx)
}

#[cfg(any(windows, test))]
fn is_webview2_exe(name: &str) -> bool {
    name.rsplit(['\\', '/'])
        .next()
        .unwrap_or(name)
        .eq_ignore_ascii_case("msedgewebview2.exe")
}

#[cfg(any(windows, test))]
fn root_webview_music_host(processes: &[(u32, u32, String)], start_pid: u32) -> Option<String> {
    let find = |pid: u32| processes.iter().find(|(p, _, _)| *p == pid);
    let mut pid = start_pid;
    for _ in 0..16 {
        let (_, ppid, name) = find(pid)?;
        if !is_webview2_exe(name) {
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

    const WEBVIEW_HOST_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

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
                    (Some(_), _) => true,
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

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) struct BridgeSnapshot {
        connected: bool,
        has_state: bool,
        repeat: RepeatMode,
        shuffle: bool,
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

    struct SoundCloudBridgeClient {
        state: Arc<std::sync::Mutex<BridgeSnapshot>>,
        cmd_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        shutdown_tx: watch::Sender<bool>,
    }

    impl SoundCloudBridgeClient {
        fn start(pipe_name: String, wake: Wake) -> Self {
            let state = Arc::new(std::sync::Mutex::new(BridgeSnapshot::default()));
            let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let shared = Arc::clone(&state);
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
                    rt.block_on(Self::run(pipe_name, shared, cmd_rx, shutdown_rx, wake));
                });
            Self {
                state,
                cmd_tx,
                shutdown_tx,
            }
        }

        fn snapshot(&self) -> BridgeSnapshot {
            self.state.lock().map(|guard| *guard).unwrap_or_default()
        }

        fn send(&self, payload: Vec<u8>) -> bool {
            self.cmd_tx.send(payload).is_ok()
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
            state: Arc<std::sync::Mutex<BridgeSnapshot>>,
            cmd_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
            shutdown_rx: watch::Receiver<bool>,
            wake: Wake,
        ) {
            Self::run_with(
                pipe_name,
                state,
                cmd_rx,
                shutdown_rx,
                wake,
                |client, data| Box::pin(Self::write_all(client, data)),
            )
            .await;
        }

        async fn run_with<F>(
            pipe_name: String,
            state: Arc<std::sync::Mutex<BridgeSnapshot>>,
            mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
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

            let mut pending_cmd: Option<Vec<u8>> = None;
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                let client = match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => c,
                    Err(_) => {
                        let changed = state.lock().is_ok_and(|mut s| {
                            if s.connected || s.has_state {
                                s.connected = false;
                                s.has_state = false;
                                true
                            } else {
                                false
                            }
                        });
                        if changed {
                            wake.notify(PLAYBACK);
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                            _ = shutdown_rx.changed() => break,
                            cmd = cmd_rx.recv() => {
                                match cmd {
                                    Some(bytes) => pending_cmd = Some(bytes),
                                    None => break,
                                }
                            }
                        }
                        continue;
                    }
                };

                if let Ok(mut s) = state.lock() {
                    s.connected = true;
                }
                wake.notify(PLAYBACK);

                if let Some(bytes) = pending_cmd.take()
                    && write_fn(&client, &bytes).await.is_err()
                {
                    pending_cmd = Some(bytes);
                    let changed = state.lock().is_ok_and(|mut s| {
                        if s.connected || s.has_state {
                            s.connected = false;
                            s.has_state = false;
                            true
                        } else {
                            false
                        }
                    });
                    if changed {
                        wake.notify(PLAYBACK);
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        _ = shutdown_rx.changed() => break,
                        cmd = cmd_rx.recv() => {
                            match cmd {
                                Some(next) => pending_cmd = Some(next),
                                None => break,
                            }
                        }
                    }
                    continue;
                }

                let mut buf = [0u8; 1024];
                let mut line = Vec::with_capacity(256);
                loop {
                    tokio::select! {
                        _ = shutdown_rx.changed() => break,
                        cmd = cmd_rx.recv() => {
                            let Some(bytes) = cmd else {
                                return;
                            };
                            if write_fn(&client, &bytes).await.is_err() {
                                pending_cmd = Some(bytes);
                                break;
                            }
                        }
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
                                                let changed = state.lock().is_ok_and(|mut s| {
                                                    let next = BridgeSnapshot {
                                                        connected: true,
                                                        has_state: true,
                                                        repeat,
                                                        shuffle,
                                                    };
                                                    if *s != next {
                                                        *s = next;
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

                let changed = state.lock().is_ok_and(|mut s| {
                    if s.connected || s.has_state {
                        s.connected = false;
                        s.has_state = false;
                        true
                    } else {
                        false
                    }
                });
                if changed {
                    wake.notify(PLAYBACK);
                }
                if *shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(800)) => {}
                    _ = shutdown_rx.changed() => break,
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn run_bridge_for_test_with_first_write_fail(
        pipe_name: String,
        state: Arc<std::sync::Mutex<BridgeSnapshot>>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
        shutdown_rx: watch::Receiver<bool>,
        wake: Wake,
    ) {
        let mut fail_once = true;
        SoundCloudBridgeClient::run_with(
            pipe_name,
            state,
            cmd_rx,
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

    impl Drop for SoundCloudBridgeClient {
        fn drop(&mut self) {
            let _ = self.shutdown_tx.send(true);
        }
    }

    #[derive(Clone, Debug)]
    pub(super) struct CommandWake(Wake);

    impl CommandWake {
        pub(super) fn wake(&self) {
            self.0.notify(COMMAND);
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
    type Artwork = Pin<Box<dyn Future<Output = Option<crate::chat::Picture>>>>;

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
                        .TimelinePropertiesChanged(&wake.handler(playback_event))?,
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

    impl WindowsSmtcListener {
        pub fn start(
            sender: watch::Sender<Option<MediaTrack>>,
        ) -> std::io::Result<(Self, SmtcController)> {
            let pending = Arc::new(AtomicU8::new(SESSION));
            let updates = pending.clone();
            let (cmd_tx, cmd_rx) = std::sync::mpsc::sync_channel(16);
            let worker = thread::Builder::new()
                .name("windows-smtc".into())
                .spawn(move || {
                    // SAFETY: the worker owns the apartment and releases it after the WinRT objects.
                    let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                        .ok()
                        .and_then(|()| {
                            let result = listen(
                                &sender,
                                &cmd_rx,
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

    fn dispatch_command(session: &Session, command: SmtcCommand) {
        let outcome = match command {
            SmtcCommand::TogglePlayPause => session.TryTogglePlayPauseAsync().map(|_| ()),
            SmtcCommand::Next => session.TrySkipNextAsync().map(|_| ()),
            SmtcCommand::Previous => session.TrySkipPreviousAsync().map(|_| ()),
            SmtcCommand::SeekMs(ms) => {
                let ticks = i64::try_from(ms.saturating_mul(10_000)).unwrap_or(i64::MAX);
                let start = session
                    .GetTimelineProperties()
                    .and_then(|timeline| timeline.StartTime())
                    .map_or(0, |time| time.Duration);
                let ticks = start.saturating_add(ticks);
                session.TryChangePlaybackPositionAsync(ticks).map(|_| ())
            }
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
        cmd_rx: &std::sync::mpsc::Receiver<SmtcCommand>,
        wake: Wake,
    ) -> windows::core::Result<()> {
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
            let mut last_timeline: Option<TimelineSample> = None;
            let mut track_identity = None;
            let mut stale_timeline = None;
            let mut soundcloud_gap: Option<Instant> = None;
            let mut local_shuffle = false;
            let mut local_repeat = RepeatMode::Off;
            let mut shuffle_grace: Option<(bool, Instant)> = None;
            let mut repeat_grace: Option<(RepeatMode, Instant)> = None;
            let mut sc_bridge: Option<SoundCloudBridgeClient> = None;
            let mut last_repeat_seek: Option<Instant> = None;
            let mut repeat_deadline: Option<Instant> = None;
            let mut was_paused = false;
            let mut metadata: Option<Metadata> = None;
            let mut artwork: Option<Artwork> = None;
            let async_waker = Waker::from(Arc::new(wake.clone()));
            loop {
                let mut events = wake.pending.swap(0, Ordering::AcqRel);
                if soundcloud_gap.is_some_and(|deadline| Instant::now() >= deadline) {
                    events |= SESSION;
                }
                if repeat_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    events |= PLAYBACK;
                    repeat_deadline = None;
                }
                if events & STOP != 0 {
                    break;
                }
                if events == 0 {
                    let wake_at = match (soundcloud_gap, repeat_deadline) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) | (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                    if let Some(deadline) = wake_at {
                        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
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
                            SessionCandidate {
                                raw_id,
                                active,
                                playback_type,
                                reported: is_reported,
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
                            false,
                            resolve_webview_music_host,
                        ) {
                            candidates[idx].raw_id = host;
                        }
                    } else {
                        webview_host_cache.clear();
                    }
                    let chosen_idx = pick_preferred_session(&candidates);
                    let source = chosen_idx.map(|idx| std::mem::take(&mut candidates[idx].raw_id));
                    let current = chosen_idx.and_then(|idx| all_sessions.get(idx).cloned());
                    let chosen_changed =
                        current.as_ref() != subscription.as_ref().map(|sub| &sub.session);
                    if sessions_changed || chosen_changed {
                        peer_watchers = all_sessions
                            .into_iter()
                            .filter(|session| current.as_ref() != Some(session))
                            .take(8)
                            .filter_map(|session| {
                                Subscription::session_watcher(session, &wake).ok()
                            })
                            .collect();
                    }
                    let prior_source = clean_source_name(&state.source_id);
                    if current.is_none()
                        && matches!(prior_source.as_str(), "SoundCloud" | "WebView2")
                    {
                        // A track switch can briefly remove the session from Windows;
                        // bridge only the immediate WinRT remove+add pair without quarter-second lag.
                        let deadline = soundcloud_gap
                            .get_or_insert_with(|| received + std::time::Duration::from_millis(40));
                        if received < *deadline {
                            continue;
                        }
                    }
                    soundcloud_gap = None;
                    let is_soundcloud_family = |id: &str| {
                        matches!(clean_source_name(id).as_str(), "SoundCloud" | "WebView2")
                    };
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
                                ));
                            } else if !use_sc_bridge {
                                sc_bridge = None;
                            }
                        }
                    } else {
                        while cmd_rx.try_recv().is_ok() {}
                        let retain_soundcloud = is_soundcloud_family(&state.source_id)
                            && source.as_deref().is_some_and(is_soundcloud_family);
                        subscription = None;
                        state.on_session_closed();
                        metadata = None;
                        artwork = None;
                        tracing::debug!(target: "yapfast_media", present = current.is_some(), "SMTC session changed");
                        last_timeline = None;
                        track_identity = None;
                        stale_timeline = None;
                        was_paused = false;
                        last_repeat_seek = None;
                        repeat_deadline = None;
                        if !retain_soundcloud {
                            local_shuffle = false;
                            local_repeat = RepeatMode::Off;
                            shuffle_grace = None;
                            repeat_grace = None;
                            sc_bridge = None;
                            sender.send_if_modified(|track| track.take().is_some());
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
                                        ));
                                    } else if !use_sc_bridge {
                                        sc_bridge = None;
                                    }
                                }
                                Err(error) => {
                                    sc_bridge = None;
                                    sender.send_if_modified(|track| track.take().is_some());
                                    tracing::debug!(%error, "could not subscribe to the Windows media session")
                                }
                            }
                        }
                        metadata_dirty = true;
                    }
                }
                if soundcloud_gap.is_some() {
                    while cmd_rx.try_recv().is_ok() {}
                    continue;
                }
                let Some(sub) = &subscription else {
                    while cmd_rx.try_recv().is_ok() {}
                    continue;
                };
                if events & COMMAND != 0 {
                    while let Ok(command) = cmd_rx.try_recv() {
                        match command {
                            SmtcCommand::SetShuffle(active) => {
                                local_shuffle = active;
                                shuffle_grace = Some((active, received + MODE_CMD_GRACE));
                            }
                            SmtcCommand::SetRepeat(mode) => {
                                local_repeat = mode;
                                repeat_grace = Some((mode, received + MODE_CMD_GRACE));
                                last_repeat_seek = None;
                            }
                            SmtcCommand::Next | SmtcCommand::Previous => {
                                last_repeat_seek = None;
                            }
                            _ => {}
                        }
                        let mut bridged = false;
                        if let Some(bridge) = sc_bridge.as_ref()
                            && bridge.snapshot().connected
                            && let Some(encoded) = encode_bridge_command(command)
                        {
                            bridged = bridge.send(encoded);
                        }
                        if !bridged {
                            dispatch_command(&sub.session, command);
                        }
                    }
                }
                metadata_dirty |= events & METADATA != 0;
                let session = &sub.session;
                let info = session.GetPlaybackInfo().ok();
                let playback_type = classify(
                    info.as_ref()
                        .and_then(|info| info.PlaybackType().ok()?.Value().ok()),
                );
                let status = info.as_ref().and_then(|info| info.PlaybackStatus().ok());
                if !matches!(status, Some(Status::Playing | Status::Paused)) {
                    tracing::debug!(target: "yapfast_media", "SMTC playback inactive");
                    metadata_dirty = true;
                    metadata = None;
                    artwork = None;
                    was_paused = false;
                    last_timeline = None;
                    track_identity = None;
                    stale_timeline = None;
                    last_repeat_seek = None;
                    repeat_deadline = None;
                    let source = std::mem::take(&mut state.source_id);
                    state.on_session_closed();
                    state.on_session_changed(source);
                    sender.send_if_modified(|track| track.take().is_some());
                    continue;
                }
                if playback_type == PlaybackType::Video {
                    state.playback_type = PlaybackType::Video;
                    artwork = None;
                    metadata = None;
                    metadata_dirty = true;
                    last_timeline = None;
                    track_identity = None;
                    stale_timeline = None;
                    last_repeat_seek = None;
                    repeat_deadline = None;
                    sender.send_if_modified(|track| track.take().is_some());
                    tracing::debug!(target: "yapfast_media", "SMTC video excluded");
                    continue;
                }
                let controls = info.as_ref().and_then(|info| info.Controls().ok());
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
                let auth_shuffle = if bridge_snap.has_state {
                    Some(bridge_snap.shuffle)
                } else if can_shuffle {
                    native_shuffle
                } else {
                    None
                };
                let auth_repeat = if bridge_snap.has_state {
                    Some(bridge_snap.repeat)
                } else if can_repeat {
                    native_repeat
                } else {
                    None
                };
                state.can_shuffle = effective_can_shuffle;
                state.can_repeat = effective_can_repeat;
                state.shuffle = resolve_mode_with_grace(
                    auth_shuffle,
                    &mut local_shuffle,
                    &mut shuffle_grace,
                    received,
                );
                state.repeat_mode = resolve_mode_with_grace(
                    auth_repeat,
                    &mut local_repeat,
                    &mut repeat_grace,
                    received,
                );
                state.on_playback_info_changed(matches!(status, Some(Status::Playing)));
                if metadata_dirty {
                    artwork = None;
                    metadata = session
                        .TryGetMediaPropertiesAsync()
                        .ok()
                        .map(|operation| Box::pin(async move { operation.await }) as Metadata);
                    metadata_dirty = false;
                }
                let mut track_changed = false;
                if let Some(pending) = metadata.as_mut()
                    && let Poll::Ready(result) = pending
                        .as_mut()
                        .poll(&mut Context::from_waker(&async_waker))
                {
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
                        let identity = (
                            updated.0.trim().to_owned(),
                            updated.1.trim().to_owned(),
                            updated.2.trim().to_owned(),
                        );
                        track_changed = track_identity.as_ref() != Some(&identity);
                        if track_changed {
                            stale_timeline = last_timeline.map(|old| (old, super::clock_ms()));
                            state.on_timeline_changed(0, 0);
                            state.position_updated_ms = Some(super::clock_ms());
                            state.thumbnail = None;
                        }
                        track_identity = Some(identity);
                        state.on_media_properties_changed(updated.0, updated.1, updated.2);
                        if state.playback_type != PlaybackType::Video {
                            artwork = Some(Box::pin(thumbnail(props)));
                        }
                    } else {
                        tracing::debug!(target: "yapfast_media", "SMTC metadata unavailable");
                    }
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
                        if rebasing || last_timeline != Some(sample) {
                            let updated_ms = sample.resolve_updated_ms(
                                last_timeline,
                                had_stale_track,
                                super::clock_ms(),
                            );
                            state.on_timeline_changed(sample.duration, sample.position);
                            state.position_updated_ms = Some(updated_ms);
                            timeline_updated = true;
                        }
                        last_timeline = Some(sample);
                    }
                }
                if !was_paused && !state.is_playing && !timeline_updated {
                    state.freeze_playing_position(super::clock_ms());
                } else if was_paused && state.is_playing && !timeline_updated {
                    state.position_updated_ms = Some(super::clock_ms());
                }
                was_paused = !state.is_playing;
                repeat_deadline = None;
                if !state.can_repeat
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
                        repeat_deadline = Some(
                            Instant::now()
                                + std::time::Duration::from_millis(trigger_ms.max(2_500)),
                        );
                    } else if est_pos < trigger_ms {
                        let wait_ms = trigger_ms.saturating_sub(est_pos).max(50);
                        repeat_deadline =
                            Some(Instant::now() + std::time::Duration::from_millis(wait_ms));
                    }
                }
                let next = state.to_media_track();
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
                if let Some(pending) = artwork.as_mut()
                    && let Poll::Ready(picture) = pending
                        .as_mut()
                        .poll(&mut Context::from_waker(&async_waker))
                {
                    artwork = None;
                    if let Some(picture) = picture {
                        state.thumbnail = Some(Arc::new(picture));
                    }
                    // Process any pending track change before publishing this result.
                    wake.notify(ASYNC);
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

    async fn thumbnail(props: Properties) -> Option<crate::chat::Picture> {
        let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.await.ok()?;
        let size = u32::try_from(stream.Size().ok()?).ok()?;
        if size == 0 || size > 2 * 1024 * 1024 {
            return None;
        }
        let input = stream.GetInputStreamAt(0).ok()?;
        let reader = DataReader::CreateDataReader(&input).ok()?;
        if reader.LoadAsync(size).ok()?.await.ok()? != size {
            return None;
        }
        let mut bytes = vec![0; size as usize];
        reader.ReadBytes(&mut bytes).ok()?;
        crate::chat::decode_picture(&bytes, 128, 128)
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
            },
            SessionCandidate {
                raw_id: "msedgewebview2.exe".into(),
                active: true,
                playback_type: PlaybackType::Music,
                reported: false,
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
    async fn soundcloud_bridge_preserves_pending_cmd_and_backs_off_on_write_error() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use tokio::io::AsyncReadExt;
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = format!(r"\\.\pipe\yapfast-sc-bridge-test-{}", std::process::id());
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let state = Arc::new(std::sync::Mutex::new(winrt::BridgeSnapshot::default()));
        let wake = winrt::Wake::for_test();

        let pipe_for_client = pipe_name.clone();
        let client_task = tokio::spawn(winrt::run_bridge_for_test_with_first_write_fail(
            pipe_for_client,
            state,
            cmd_rx,
            shutdown_rx,
            wake,
        ));

        // Let client enter the disconnected wait branch first, then create the first
        // server instance and queue a command so `pending_cmd` is populated before connect.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let first_server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .unwrap();
        let payload = b"{\"cmd\":\"set_shuffle\",\"active\":true}\n".to_vec();
        cmd_tx.send(payload.clone()).unwrap();

        first_server.connect().await.unwrap();
        drop(first_server);

        // Client's pending_cmd write fails -> preserves payload and backs off 2s before retry.
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let second_server = ServerOptions::new().create(&pipe_name).unwrap();
        second_server.connect().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(1500),
            "bridge must back off after write failure instead of tight-looping"
        );
        let mut received = vec![0u8; payload.len()];
        let mut reader = second_server;
        let n = tokio::time::timeout(Duration::from_secs(2), reader.read(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&received[..n], payload.as_slice());
        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    }
}
