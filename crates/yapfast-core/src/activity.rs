//! Game activity detection, media sessions, and Rich Presence management.

pub mod windows_smtc;

#[cfg(feature = "discord")]
use crate::chat::Activity;
use std::collections::BTreeMap;

fn default_true() -> bool {
    true
}

/// An identified application or game.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AppIdentity {
    pub id: String,
    pub display_name: String,
    pub icon_url: Option<String>,
    pub running: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub started_ms: Option<u64>,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub party: Option<(u64, u64)>,
    #[serde(default)]
    pub large_image: Option<String>,
    #[serde(default)]
    pub large_text: Option<String>,
    #[serde(default)]
    pub small_image: Option<String>,
    #[serde(default)]
    pub small_text: Option<String>,
}

/// Repeat mode for desktop media playback controls (SoundCloud / SMTC cycle).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RepeatMode {
    #[default]
    Off = 0,
    All = 1,
    One = 2,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn as_i32(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::All => 1,
            Self::One => 2,
        }
    }

    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::All,
            2 => Self::One,
            _ => Self::Off,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaObservation {
    pub generation: u64,
    pub session_gen: u64,
    pub requested: Option<std::time::Instant>,
    pub metadata: Option<std::time::Instant>,
    pub thumbnail_request: Option<std::time::Instant>,
    pub thumbnail_ready: Option<std::time::Instant>,
    /// Latest completed transport request; never serialized or shared in presence.
    pub seek_result: Option<(u64, bool)>,
}

/// A media session track (from SMTC, Spotify, or compatible player).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaTrack {
    #[serde(skip)]
    pub observation: MediaObservation,
    /// An ambiguous session can enrich an identified music RPC, but cannot win on its own.
    #[serde(default)]
    pub requires_music_rpc: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: u64,
    pub position_ms: u64,
    #[serde(default)]
    pub position_updated_ms: Option<u64>,
    pub is_playing: bool,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat_mode: RepeatMode,
    #[serde(default = "default_true")]
    pub can_play_pause: bool,
    #[serde(default = "default_true")]
    pub can_play: bool,
    #[serde(default = "default_true")]
    pub can_pause: bool,
    #[serde(default = "default_true")]
    pub can_previous: bool,
    #[serde(default = "default_true")]
    pub can_next: bool,
    #[serde(default = "default_true")]
    pub can_seek: bool,
    #[serde(default)]
    pub can_shuffle: bool,
    #[serde(default)]
    pub can_repeat: bool,
    pub thumbnail_url: Option<String>,
    #[serde(skip)]
    pub thumbnail: Option<std::sync::Arc<crate::chat::Picture>>,
    pub url: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

impl Default for MediaTrack {
    fn default() -> Self {
        Self {
            observation: MediaObservation::default(),
            requires_music_rpc: false,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 0,
            position_ms: 0,
            position_updated_ms: None,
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
            thumbnail_url: None,
            thumbnail: None,
            url: None,
            source: None,
        }
    }
}

/// User configuration rule for a specific game/application.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct GameActivityRule {
    pub executable: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub custom_name: Option<String>,
}

/// Deterministic test scenarios for Fake Discord and WSL2 manual GUI verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SimulatedScenario {
    /// 1. Single game running (Minecraft).
    SingleGame = 1,
    /// 2. Three simultaneous games (VALORANT, Minecraft, Subnautica).
    ThreeGames = 2,
    /// 3. Selective: VALORANT & Minecraft disabled, Subnautica active.
    SelectiveGames = 3,
    /// 4. All games disabled.
    AllGamesDisabled = 4,
    /// 5. Music playing with album artwork and progress bar.
    MusicPlaying = 5,
    /// 6. Music paused.
    MusicPaused = 6,
    /// 7. Game and music active simultaneously.
    GameAndMusic = 7,
    /// 8. Rich presence with party/lobby and timestamps.
    RichPresenceParty = 8,
    /// 9. Activity with missing/invalid image data.
    MissingArtwork = 9,
    /// 10. No activity available.
    NoActivity = 10,
}

impl SimulatedScenario {
    pub fn from_index(index: i32) -> Option<Self> {
        match index {
            1 => Some(Self::SingleGame),
            2 => Some(Self::ThreeGames),
            3 => Some(Self::SelectiveGames),
            4 => Some(Self::AllGamesDisabled),
            5 => Some(Self::MusicPlaying),
            6 => Some(Self::MusicPaused),
            7 => Some(Self::GameAndMusic),
            8 => Some(Self::RichPresenceParty),
            9 => Some(Self::MissingArtwork),
            10 => Some(Self::NoActivity),
            _ => None,
        }
    }
}

/// Trait for platform-specific process/application detection.
pub trait ProcessDetector: Send + Sync {
    fn detect(&mut self) -> Vec<AppIdentity>;
}

/// Trait for platform-specific media playback detection (e.g. SMTC, MPRIS).
pub trait MediaDetector: Send + Sync {
    fn detect(&mut self) -> Option<MediaTrack>;
}

/// Mock process detector for testing and simulation.
#[derive(Clone, Debug, Default)]
pub struct MockProcessDetector {
    pub apps: Vec<AppIdentity>,
}

impl ProcessDetector for MockProcessDetector {
    fn detect(&mut self) -> Vec<AppIdentity> {
        self.apps.clone()
    }
}

/// Mock media detector for testing and simulation.
#[derive(Clone, Debug, Default)]
pub struct MockMediaDetector {
    pub track: Option<MediaTrack>,
}

impl MediaDetector for MockMediaDetector {
    fn detect(&mut self) -> Option<MediaTrack> {
        self.track.clone()
    }
}

/// Reserved priority identifier for the user-configured Custom Activity entry.
pub const CUSTOM_ACTIVITY_ID: &str = "custom";

/// Activity kind supported by the Custom Activity builder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(i32)]
pub enum CustomActivityKind {
    #[default]
    Playing = 0,
    Listening = 1,
    Watching = 2,
    Competing = 3,
    Streaming = 4,
}

impl CustomActivityKind {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Listening,
            2 => Self::Watching,
            3 => Self::Competing,
            4 => Self::Streaming,
            _ => Self::Playing,
        }
    }

    pub fn index(self) -> i32 {
        self as i32
    }

    /// Numeric Discord Gateway activity type (`Playing=0`, `Streaming=1`,
    /// `Listening=2`, `Watching=3`, `Competing=5`).
    pub fn discord_type(self) -> u8 {
        match self {
            Self::Playing => 0,
            Self::Streaming => 1,
            Self::Listening => 2,
            Self::Watching => 3,
            Self::Competing => 5,
        }
    }
}

/// User-defined Rich Presence entry configured when the Custom Activity plugin is enabled.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CustomActivity {
    pub enabled: bool,
    pub kind: CustomActivityKind,
    pub name: String,
    pub details: String,
    pub state: String,
    pub large_image: String,
    pub large_text: String,
    pub small_image: String,
    pub small_text: String,
    pub stream_url: String,
    pub show_elapsed: bool,
    pub started_ms: Option<u64>,
}

impl CustomActivity {
    pub fn is_active(&self) -> bool {
        self.enabled && !self.name.trim().is_empty()
    }

    pub fn valid_stream_url(&self) -> Option<&str> {
        if self.kind != CustomActivityKind::Streaming {
            return None;
        }
        let url = self.stream_url.trim();
        (url.starts_with("https://") && !url.chars().any(char::is_control)).then_some(url)
    }
}

/// The outcome of the activity selection policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectedActivity {
    /// Sharing is disabled globally.
    SharingDisabled,
    /// No running or permitted activity available.
    None,
    /// A selected game/application.
    Game(AppIdentity),
    /// A media track.
    Media(MediaTrack),
    /// User-defined custom Rich Presence activity.
    Custom(CustomActivity),
}

/// Which local/remote source(s) currently drive Music RPC metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MusicSourceKind {
    #[default]
    None,
    Smtc,
    Rpc,
    SmtcAndRpc,
}

/// Honest separation between local playback state and Discord presence confirmation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PublicationStatus {
    #[default]
    None,
    NowPlaying,
    UpdatingOnDiscord,
    SentToDiscord,
    ActiveOnDiscord,
    RateLimited,
    Unavailable,
    LocalPreviewDisabled,
    LocalPreview,
    Simulated,
}

/// Privacy-safe monotonic timing snapshot for the most recent track transition.
/// Stores elapsed millisecond deltas only (never track titles, artists, or URLs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackTransitionDiag {
    pub generation: u64,
    pub started_at: Option<std::time::Instant>,
    pub command_ms: Option<u64>,
    pub artwork_request_ms: Option<u64>,
    pub queued_ms: Option<u64>,
    pub eligible_ms: Option<u64>,
    pub smtc_metadata_ms: Option<u64>,
    pub local_state_ms: Option<u64>,
    pub ui_title_ms: Option<u64>,
    pub thumbnail_ready_ms: Option<u64>,
    pub ui_artwork_ms: Option<u64>,
    pub rpc_metadata_ms: Option<u64>,
    pub rpc_received: Option<std::time::Instant>,
    pub external_started_ms: Option<u64>,
    pub external_finished_ms: Option<u64>,
    pub op3_written_ms: Option<u64>,
    pub confirmed_ms: Option<u64>,
}

impl TrackTransitionDiag {
    pub fn begin(&mut self, now: std::time::Instant, from_command: bool) {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.started_at = Some(now);
        self.command_ms = from_command.then_some(0);
        self.artwork_request_ms = None;
        self.queued_ms = None;
        self.eligible_ms = None;
        self.smtc_metadata_ms = None;
        self.local_state_ms = None;
        self.ui_title_ms = None;
        self.thumbnail_ready_ms = None;
        self.ui_artwork_ms = None;
        self.rpc_metadata_ms = None;
        self.rpc_received = None;
        self.external_started_ms = None;
        self.external_finished_ms = None;
        self.op3_written_ms = None;
        self.confirmed_ms = None;
    }

    pub fn elapsed_ms(&self, now: std::time::Instant) -> u64 {
        self.started_at.map_or(0, |start| {
            now.saturating_duration_since(start).as_millis() as u64
        })
    }

    pub fn mark_smtc_metadata(&mut self, now: std::time::Instant) {
        if self.started_at.is_none() {
            self.begin(now, false);
        }
        if self.smtc_metadata_ms.is_none() {
            self.smtc_metadata_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_local_state(&mut self, now: std::time::Instant) {
        if self.started_at.is_none() {
            self.begin(now, false);
        }
        if self.local_state_ms.is_none() {
            self.local_state_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_ui_title(&mut self, now: std::time::Instant) {
        if self.started_at.is_some() && self.ui_title_ms.is_none() {
            self.ui_title_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_thumbnail_ready(&mut self, now: std::time::Instant) {
        if self.started_at.is_some() && self.thumbnail_ready_ms.is_none() {
            self.thumbnail_ready_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_ui_artwork(&mut self, now: std::time::Instant) {
        if self.started_at.is_some() && self.ui_artwork_ms.is_none() {
            self.ui_artwork_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_rpc_metadata(&mut self, now: std::time::Instant) {
        if self.started_at.is_some_and(|start| now >= start) && self.rpc_metadata_ms.is_none() {
            self.rpc_received = Some(now);
            self.rpc_metadata_ms = Some(self.elapsed_ms(now));
        }
    }

    #[cfg(feature = "discord")]
    pub fn observe_rpc(&mut self, timing: yapfast_discord::own_activity::RpcTiming) {
        self.mark_rpc_metadata(timing.received);
        if self.rpc_received == Some(timing.received)
            && self.external_started_ms.is_none()
            && let Some((began, ended)) = timing.external
            && began >= timing.received
            && ended >= began
        {
            self.external_started_ms = Some(self.elapsed_ms(began));
            self.external_finished_ms = Some(self.elapsed_ms(ended));
        }
    }

    pub fn mark_op3_written(&mut self, now: std::time::Instant) {
        if self.started_at.is_some() && self.op3_written_ms.is_none() {
            self.op3_written_ms = Some(self.elapsed_ms(now));
        }
    }

    pub fn mark_confirmed(&mut self, now: std::time::Instant) {
        if self.started_at.is_some() && self.confirmed_ms.is_none() {
            self.confirmed_ms = Some(self.elapsed_ms(now));
        }
    }
}

/// Coordinates registered applications, media tracks, user preferences, and activity selection.
#[derive(Clone, Debug)]
pub struct ActivityManager {
    pub registered_apps: BTreeMap<String, AppIdentity>,
    pub rules: BTreeMap<String, GameActivityRule>,
    pub active_media: Option<MediaTrack>,
    simulated_media: Option<MediaTrack>,
    pub custom_activity: Option<CustomActivity>,
    pub priority_order: Vec<String>,
    pub preferred_app_id: Option<String>,
    pub global_sharing_enabled: bool,
    pub keep_music_while_paused: bool,
    pub preferred_music_player: Option<String>,
    pub active_scenario: Option<SimulatedScenario>,
    pub live_rpc_app_id: Option<String>,
    pub last_transition: TrackTransitionDiag,
}

impl Default for ActivityManager {
    fn default() -> Self {
        Self {
            registered_apps: BTreeMap::new(),
            rules: BTreeMap::new(),
            active_media: None,
            simulated_media: None,
            custom_activity: None,
            priority_order: Vec::new(),
            preferred_app_id: None,
            global_sharing_enabled: true,
            keep_music_while_paused: true,
            preferred_music_player: None,
            active_scenario: None,
            live_rpc_app_id: None,
            last_transition: TrackTransitionDiag::default(),
        }
    }
}

impl ActivityManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates running processes reported by detector.
    pub fn update_detected_processes(&mut self, detected: Vec<AppIdentity>, now_ms: u64) {
        // Mark existing apps not in detected as not running
        for app in self.registered_apps.values_mut() {
            app.running = false;
        }
        for mut app in detected {
            let key = app.id.to_lowercase();
            if let Some(rule) = self.rules.get(&key) {
                app.enabled = rule.enabled;
                app.priority = rule.priority;
                if let Some(custom) = &rule.custom_name {
                    app.display_name = custom.clone();
                }
            }
            if app.started_ms.is_none() {
                app.started_ms = Some(now_ms);
            }
            self.registered_apps.insert(key, app);
        }
    }

    /// Sets or updates a user rule for an application.
    pub fn set_rule(
        &mut self,
        executable: &str,
        enabled: bool,
        priority: u32,
        custom_name: Option<String>,
    ) {
        let key = executable.to_lowercase();
        let rule = GameActivityRule {
            executable: executable.to_string(),
            name: custom_name
                .clone()
                .unwrap_or_else(|| executable.to_string()),
            enabled,
            priority,
            custom_name: custom_name.clone(),
        };
        self.rules.insert(key.clone(), rule);
        if let Some(app) = self.registered_apps.get_mut(&key) {
            app.enabled = enabled;
            app.priority = priority;
            if let Some(custom) = custom_name {
                app.display_name = custom;
            }
        }
    }

    /// Finds a rule by its configured identity or a known executable alias.
    pub fn rule_for(&self, name: &str) -> Option<&GameActivityRule> {
        let key = activity_key(name);
        if key != "wallpaper engine" {
            return self.rules.get(&key);
        }
        self.rules
            .values()
            .filter(|rule| activity_key(&rule.executable) == key)
            .min_by_key(|rule| (rule.enabled, rule.executable.as_str()))
    }

    pub fn activity_enabled(&self, name: &str) -> bool {
        self.rule_for(name).is_none_or(|rule| rule.enabled)
    }

    /// Removes an application rule and its registered entry.
    pub fn remove_app(&mut self, id: &str) {
        let key = id.to_lowercase();
        self.rules.remove(&key);
        self.registered_apps.remove(&key);
        self.priority_order.retain(|entry| entry != &key);
        if self.preferred_app_id.as_deref() == Some(&key) {
            self.preferred_app_id = None;
        }
    }

    /// Sets manual priority preference for a specific application.
    pub fn set_preferred_app(&mut self, id: Option<String>) {
        self.preferred_app_id = id.map(|s| s.to_lowercase());
    }

    /// Sets the active Custom Activity configuration (or `None` when the plugin is off).
    pub fn set_custom_activity(&mut self, custom: Option<CustomActivity>) {
        self.custom_activity = custom;
    }

    /// Replaces the unified activity priority order (lowercased, deduplicated).
    pub fn set_priority_order(&mut self, order: Vec<String>) {
        let mut clean = Vec::with_capacity(order.len());
        for entry in order {
            let key = entry.trim().to_lowercase();
            if !key.is_empty() && !clean.contains(&key) {
                clean.push(key);
            }
        }
        self.priority_order = clean;
    }

    /// Current raw media track (simulated when a preview scenario is active).
    pub fn raw_media(&self) -> Option<&MediaTrack> {
        if self.active_scenario.is_some() {
            self.simulated_media.as_ref()
        } else {
            self.active_media.as_ref()
        }
    }

    /// Lowercase identifier for the active media source in the priority list.
    pub fn media_priority_id(&self) -> Option<String> {
        let track = self.raw_media()?;
        Some(
            track
                .source
                .as_deref()
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .map_or_else(|| "media".to_owned(), str::to_lowercase),
        )
    }

    /// Unified visible IDs ordered by saved priority, followed by new entries.
    pub fn ordered_priority_ids(&self, include_custom: bool) -> Vec<String> {
        let mut known = Vec::new();
        let mut games: Vec<&AppIdentity> = self.registered_apps.values().collect();
        games.sort_by(|a, b| {
            b.running
                .cmp(&a.running)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.started_ms.cmp(&b.started_ms))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        let media_id = self
            .raw_media()
            .filter(|track| !track.requires_music_rpc)
            .and_then(|_| self.media_priority_id())
            .filter(|id| !self.registered_apps.contains_key(id));

        if include_custom {
            known.push(CUSTOM_ACTIVITY_ID.to_owned());
        }
        for app in games {
            let key = app.id.to_lowercase();
            if !known.contains(&key) {
                known.push(key);
            }
        }
        if let Some(media) = media_id
            && !known.contains(&media)
        {
            known.push(media);
        }

        let mut ordered = Vec::with_capacity(known.len());
        for saved in &self.priority_order {
            if known.contains(saved) && !ordered.contains(saved) {
                ordered.push(saved.clone());
            }
        }
        // When `custom` has not yet been placed explicitly relative to games,
        // keep newly enabled custom activity easy to preview at the front unless
        // a preferred game was chosen earlier.
        for key in known {
            if !ordered.contains(&key) {
                if key == CUSTOM_ACTIVITY_ID
                    && self
                        .custom_activity
                        .as_ref()
                        .is_some_and(CustomActivity::is_active)
                    && self.preferred_app_id.is_none()
                    && !ordered.is_empty()
                {
                    ordered.insert(0, key);
                } else {
                    ordered.push(key);
                }
            }
        }
        ordered
    }

    /// Moves an item within the visible priority list and updates `priority_order`.
    pub fn move_priority(&mut self, from: usize, to: usize, visible_ids: &[String]) -> Vec<String> {
        let mut next: Vec<String> = visible_ids.iter().map(|id| id.to_lowercase()).collect();
        if from < next.len() && to < next.len() && from != to {
            let item = next.remove(from);
            next.insert(to, item);
        }
        for saved in &self.priority_order {
            if !next.contains(saved) {
                next.push(saved.clone());
            }
        }
        self.set_priority_order(next);
        self.preferred_app_id = None;
        self.priority_order.clone()
    }

    /// Whether the active custom activity ranks ahead of all running enabled detected apps and active music.
    pub fn custom_outranks_detected(&self) -> bool {
        let Some(custom) = self.custom_activity.as_ref().filter(|c| c.is_active()) else {
            return false;
        };
        let _ = custom;
        let mut running_other: Vec<String> = self
            .registered_apps
            .values()
            .filter(|app| {
                app.running
                    && self
                        .rule_for(&app.id)
                        .map_or(app.enabled, |rule| rule.enabled)
            })
            .map(|app| app.id.to_lowercase())
            .collect();
        if self
            .enabled_media()
            .is_some_and(|track| !track.requires_music_rpc)
            && let Some(media_id) = self.media_priority_id()
            && !running_other.contains(&media_id)
        {
            running_other.push(media_id);
        }
        if running_other.is_empty() {
            return true;
        }
        if let Some(custom_pos) = self
            .priority_order
            .iter()
            .position(|id| id == CUSTOM_ACTIVITY_ID)
        {
            let first_other_pos = self
                .priority_order
                .iter()
                .position(|id| running_other.contains(id));
            first_other_pos.is_none_or(|other_pos| custom_pos < other_pos)
        } else {
            self.preferred_app_id
                .as_ref()
                .is_none_or(|pref| !running_other.contains(pref))
        }
    }

    /// Enables or disables global activity sharing.
    pub fn set_global_sharing(&mut self, enabled: bool) {
        self.global_sharing_enabled = enabled;
    }

    /// Updates the active media track.
    pub fn set_media_track(&mut self, track: Option<MediaTrack>) {
        self.active_media = track;
    }

    /// Optimistically seeks the active or simulated media track to `position_ms`.
    pub fn seek_media(&mut self, position_ms: u64, now_ms: u64) {
        let target = if self.active_scenario.is_some() {
            self.simulated_media.as_mut()
        } else {
            self.active_media.as_mut()
        };
        if let Some(track) = target {
            track.position_ms = if track.duration_ms == 0 {
                position_ms
            } else {
                position_ms.min(track.duration_ms)
            };
            track.position_updated_ms = Some(now_ms);
        }
    }

    /// Sets a simulated scenario for Fake Discord or manual testing.
    pub fn set_simulated_scenario(&mut self, scenario: Option<SimulatedScenario>) {
        if self.active_scenario.is_some() && scenario.is_none() {
            self.registered_apps.clear();
            self.simulated_media = None;
        }
        self.active_scenario = scenario;
        if let Some(s) = scenario {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            self.load_scenario_state(s, now);
        }
    }

    /// Populates scenario apps and media state into the manager.
    pub fn load_scenario_state(&mut self, scenario: SimulatedScenario, now_ms: u64) {
        self.registered_apps.clear();
        self.simulated_media = None;

        match scenario {
            SimulatedScenario::SingleGame => {
                let mut app = AppIdentity {
                    id: "minecraft.exe".into(),
                    display_name: "Minecraft".into(),
                    icon_url: Some("icons/play.svg".into()),
                    running: true,
                    enabled: true,
                    priority: 0,
                    started_ms: Some(now_ms.saturating_sub(1_240_000)),
                    details: Some("Exploring Caves".into()),
                    state: Some("Survival Mode".into()),
                    party: None,
                    large_image: Some("icons/play.svg".into()),
                    large_text: Some("Minecraft 1.20".into()),
                    small_image: None,
                    small_text: None,
                };
                if let Some(rule) = self.rules.get("minecraft.exe") {
                    app.enabled = rule.enabled;
                    app.priority = rule.priority;
                }
                self.registered_apps.insert("minecraft.exe".into(), app);
            }
            SimulatedScenario::ThreeGames => {
                let games = vec![
                    AppIdentity {
                        id: "valorant.exe".into(),
                        display_name: "VALORANT".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: true,
                        priority: 10,
                        started_ms: Some(now_ms.saturating_sub(3_600_000)),
                        details: Some("Competitive".into()),
                        state: Some("In Match (Score 11-9)".into()),
                        party: Some((5, 5)),
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Ascent".into()),
                        small_image: Some("icons/play.svg".into()),
                        small_text: Some("Ranked".into()),
                    },
                    AppIdentity {
                        id: "minecraft.exe".into(),
                        display_name: "Minecraft".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: true,
                        priority: 5,
                        started_ms: Some(now_ms.saturating_sub(2_400_000)),
                        details: Some("Exploring Caves".into()),
                        state: Some("Survival Mode".into()),
                        party: None,
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Minecraft 1.20".into()),
                        small_image: None,
                        small_text: None,
                    },
                    AppIdentity {
                        id: "subnautica.exe".into(),
                        display_name: "Subnautica".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: true,
                        priority: 0,
                        started_ms: Some(now_ms.saturating_sub(1_800_000)),
                        details: Some("Grand Reef".into()),
                        state: Some("Piloting Cyclops".into()),
                        party: None,
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Subnautica".into()),
                        small_image: None,
                        small_text: None,
                    },
                ];
                for mut app in games {
                    let key = app.id.to_lowercase();
                    if let Some(rule) = self.rules.get(&key) {
                        app.enabled = rule.enabled;
                        app.priority = rule.priority;
                    }
                    self.registered_apps.insert(key, app);
                }
            }
            SimulatedScenario::SelectiveGames => {
                // Preset where VALORANT and Minecraft are disabled
                let games = vec![
                    AppIdentity {
                        id: "valorant.exe".into(),
                        display_name: "VALORANT".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: false,
                        priority: 10,
                        started_ms: Some(now_ms.saturating_sub(3_600_000)),
                        details: Some("Competitive".into()),
                        state: Some("In Match (Score 11-9)".into()),
                        party: Some((5, 5)),
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Ascent".into()),
                        small_image: Some("icons/play.svg".into()),
                        small_text: Some("Ranked".into()),
                    },
                    AppIdentity {
                        id: "minecraft.exe".into(),
                        display_name: "Minecraft".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: false,
                        priority: 5,
                        started_ms: Some(now_ms.saturating_sub(2_400_000)),
                        details: Some("Exploring Caves".into()),
                        state: Some("Survival Mode".into()),
                        party: None,
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Minecraft 1.20".into()),
                        small_image: None,
                        small_text: None,
                    },
                    AppIdentity {
                        id: "subnautica.exe".into(),
                        display_name: "Subnautica".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: true,
                        priority: 0,
                        started_ms: Some(now_ms.saturating_sub(1_800_000)),
                        details: Some("Grand Reef".into()),
                        state: Some("Piloting Cyclops".into()),
                        party: None,
                        large_image: Some("icons/play.svg".into()),
                        large_text: Some("Subnautica".into()),
                        small_image: None,
                        small_text: None,
                    },
                ];
                for app in games {
                    self.registered_apps.insert(app.id.clone(), app);
                }
            }
            SimulatedScenario::AllGamesDisabled => {
                let games = vec![
                    AppIdentity {
                        id: "valorant.exe".into(),
                        display_name: "VALORANT".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: false,
                        priority: 10,
                        started_ms: Some(now_ms.saturating_sub(3_600_000)),
                        details: None,
                        state: None,
                        party: None,
                        large_image: None,
                        large_text: None,
                        small_image: None,
                        small_text: None,
                    },
                    AppIdentity {
                        id: "minecraft.exe".into(),
                        display_name: "Minecraft".into(),
                        icon_url: Some("icons/play.svg".into()),
                        running: true,
                        enabled: false,
                        priority: 5,
                        started_ms: Some(now_ms.saturating_sub(2_400_000)),
                        details: None,
                        state: None,
                        party: None,
                        large_image: None,
                        large_text: None,
                        small_image: None,
                        small_text: None,
                    },
                ];
                for app in games {
                    self.registered_apps.insert(app.id.clone(), app);
                }
            }
            SimulatedScenario::MusicPlaying => {
                self.simulated_media = Some(MediaTrack {
                    requires_music_rpc: false,
                    title: "Starboy".into(),
                    artist: "The Weeknd".into(),
                    album: "Starboy".into(),
                    duration_ms: 230_000,
                    position_ms: 68_000,
                    position_updated_ms: Some(now_ms),
                    is_playing: true,
                    thumbnail_url: Some("icons/volume-2.svg".into()),
                    thumbnail: None,
                    url: Some("https://open.spotify.com".into()),
                    source: Some("Spotify".into()),
                    ..Default::default()
                });
            }
            SimulatedScenario::MusicPaused => {
                self.simulated_media = Some(MediaTrack {
                    requires_music_rpc: false,
                    title: "Blinding Lights".into(),
                    artist: "The Weeknd".into(),
                    album: "After Hours".into(),
                    duration_ms: 200_000,
                    position_ms: 104_000,
                    position_updated_ms: Some(now_ms),
                    is_playing: false,
                    thumbnail_url: Some("icons/volume-2.svg".into()),
                    thumbnail: None,
                    url: Some("https://open.spotify.com".into()),
                    source: Some("Spotify".into()),
                    ..Default::default()
                });
            }
            SimulatedScenario::GameAndMusic => {
                let app = AppIdentity {
                    id: "cyberpunk2077.exe".into(),
                    display_name: "Cyberpunk 2077".into(),
                    icon_url: Some("icons/play.svg".into()),
                    running: true,
                    enabled: true,
                    priority: 5,
                    started_ms: Some(now_ms.saturating_sub(4_500_000)),
                    details: Some("Night City".into()),
                    state: Some("Roaming Westbrook".into()),
                    party: None,
                    large_image: Some("icons/play.svg".into()),
                    large_text: Some("Cyberpunk 2077".into()),
                    small_image: None,
                    small_text: None,
                };
                self.registered_apps.insert(app.id.clone(), app);
                self.simulated_media = Some(MediaTrack {
                    requires_music_rpc: false,
                    title: "Starboy".into(),
                    artist: "The Weeknd".into(),
                    album: "Starboy".into(),
                    duration_ms: 230_000,
                    position_ms: 68_000,
                    position_updated_ms: Some(now_ms),
                    is_playing: true,
                    thumbnail_url: Some("icons/volume-2.svg".into()),
                    thumbnail: None,
                    url: Some("https://open.spotify.com".into()),
                    source: Some("Spotify".into()),
                    ..Default::default()
                });
            }
            SimulatedScenario::RichPresenceParty => {
                let app = AppIdentity {
                    id: "rocketleague.exe".into(),
                    display_name: "Rocket League".into(),
                    icon_url: Some("icons/play.svg".into()),
                    running: true,
                    enabled: true,
                    priority: 0,
                    started_ms: Some(now_ms.saturating_sub(180_000)),
                    details: Some("Ranked Doubles 2v2".into()),
                    state: Some("In Lobby".into()),
                    party: Some((2, 5)),
                    large_image: Some("icons/play.svg".into()),
                    large_text: Some("Champion II".into()),
                    small_image: Some("icons/play.svg".into()),
                    small_text: Some("In Party".into()),
                };
                self.registered_apps.insert(app.id.clone(), app);
            }
            SimulatedScenario::MissingArtwork => {
                let app = AppIdentity {
                    id: "custom_indie.exe".into(),
                    display_name: "My Indie Game".into(),
                    icon_url: None,
                    running: true,
                    enabled: true,
                    priority: 0,
                    started_ms: Some(now_ms.saturating_sub(600_000)),
                    details: Some("Custom Prototype".into()),
                    state: Some("Testing Build".into()),
                    party: None,
                    large_image: None,
                    large_text: None,
                    small_image: None,
                    small_text: None,
                };
                self.registered_apps.insert(app.id.clone(), app);
            }
            SimulatedScenario::NoActivity => {}
        }
    }

    /// Resolves the currently active activity deterministically.
    pub fn resolve(&self, now_ms: u64) -> SelectedActivity {
        // 1. Global switch check
        if !self.global_sharing_enabled {
            return SelectedActivity::SharingDisabled;
        }

        // 2. Collect candidates: running and enabled
        let mut candidates: Vec<&AppIdentity> = self
            .registered_apps
            .values()
            .filter(|app| {
                app.running
                    && self
                        .rule_for(&app.id)
                        .map_or(app.enabled, |rule| rule.enabled)
            })
            .collect();

        let active_custom = self
            .custom_activity
            .as_ref()
            .filter(|custom| custom.is_active());
        let active_media = self
            .enabled_media()
            .filter(|track| !track.requires_music_rpc);
        let media_id = self.media_priority_id();

        // 3. Explicit drag-and-drop unified priority order
        if !self.priority_order.is_empty() {
            for key in &self.priority_order {
                if key == CUSTOM_ACTIVITY_ID {
                    if let Some(custom) = active_custom {
                        return SelectedActivity::Custom(custom.clone());
                    }
                    continue;
                }
                if let Some(app) = candidates
                    .iter()
                    .find(|app| app.id.eq_ignore_ascii_case(key))
                {
                    let mut app = (*app).clone();
                    if app.started_ms.is_none() {
                        app.started_ms = Some(now_ms);
                    }
                    return SelectedActivity::Game(app);
                }
                if media_id.as_deref() == Some(key.as_str())
                    && let Some(track) = active_media
                {
                    return SelectedActivity::Media(track.clone());
                }
            }
        }

        // 4. Legacy preferred application fallback
        if let Some(preferred) = &self.preferred_app_id
            && let Some(app) = candidates
                .iter()
                .find(|app| app.id.to_lowercase() == *preferred)
        {
            let mut app = (*app).clone();
            if app.started_ms.is_none() {
                app.started_ms = Some(now_ms);
            }
            return SelectedActivity::Game(app);
        }

        // 5. Active Custom Activity fallback (when enabled and not placed below games)
        if let Some(custom) = active_custom {
            return SelectedActivity::Custom(custom.clone());
        }

        // 6. Sort candidates: highest priority first, then earliest started_ms, then display name
        candidates.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.started_ms.cmp(&b.started_ms))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        if let Some(top) = candidates.first() {
            let mut app = (*top).clone();
            if app.started_ms.is_none() {
                app.started_ms = Some(now_ms);
            }
            return SelectedActivity::Game(app);
        }

        if let Some(media) = active_media {
            return SelectedActivity::Media(media.clone());
        }

        SelectedActivity::None
    }

    pub fn enabled_media(&self) -> Option<&MediaTrack> {
        self.raw_media().filter(|track| {
            if !self.keep_music_while_paused && !track.is_playing {
                return false;
            }
            let key = track
                .source
                .as_deref()
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .unwrap_or("media");
            self.activity_enabled(key)
        })
    }

    pub fn set_keep_music_while_paused(&mut self, keep: bool) {
        self.keep_music_while_paused = keep;
    }

    pub fn set_preferred_music_player(&mut self, player: Option<String>) {
        self.preferred_music_player = player
            .as_deref()
            .and_then(windows_smtc::normalize_preferred_player)
            .map(str::to_owned);
    }

    pub fn music_source_kind(&self, rpc_music_active: bool) -> MusicSourceKind {
        let smtc_active = self.raw_media().is_some();
        match (smtc_active, rpc_music_active) {
            (true, true) => MusicSourceKind::SmtcAndRpc,
            (true, false) => MusicSourceKind::Smtc,
            (false, true) => MusicSourceKind::Rpc,
            (false, false) => MusicSourceKind::None,
        }
    }

    #[cfg(feature = "discord")]
    pub fn to_discord_activity(&self, now_ms: u64) -> Option<Activity> {
        self.resolve(now_ms).into_discord_activity(now_ms)
    }
}

/// Windows detection and Discord can name the same app differently.
#[cfg(feature = "discord")]
pub use yapfast_discord::game_detection::custom_games::activity_key;

#[cfg(not(feature = "discord"))]
pub fn activity_key(name: &str) -> String {
    let basename = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .to_lowercase();
    match basename.strip_suffix(".exe").unwrap_or(&basename) {
        "wallpaper32" | "wallpaper64" | "wallpaperui" | "webwallpaper32" | "wallpaper engine" => {
            "wallpaper engine".into()
        }
        _ => name.to_lowercase(),
    }
}

#[cfg(feature = "discord")]
impl SelectedActivity {
    pub fn into_discord_activity(self, now_ms: u64) -> Option<Activity> {
        match self {
            SelectedActivity::SharingDisabled | SelectedActivity::None => None,
            SelectedActivity::Game(app) => Some(Activity {
                kind: yapfast_discord::activity::Kind::Playing,
                name: app.display_name.into_boxed_str(),
                details: app.details.map(String::into_boxed_str),
                state: app.state.map(String::into_boxed_str),
                party: app.party,
                party_id: None,
                application_id: None,
                start: app.started_ms,
                end: None,
                large_image: app.large_image.or(app.icon_url).map(String::into_boxed_str),
                large_text: app.large_text.map(String::into_boxed_str),
                small_image: app.small_image.map(String::into_boxed_str),
                small_text: app.small_text.map(String::into_boxed_str),
                url: None,
                link: None,
                emoji: None,
            }),
            SelectedActivity::Custom(custom) => {
                if !custom.is_active() {
                    return None;
                }
                let opt = |value: &str| {
                    let trimmed = value.trim();
                    (!trimmed.is_empty()).then(|| Box::from(trimmed))
                };
                let kind = match custom.kind {
                    CustomActivityKind::Playing => yapfast_discord::activity::Kind::Playing,
                    CustomActivityKind::Listening => yapfast_discord::activity::Kind::Listening,
                    CustomActivityKind::Watching => yapfast_discord::activity::Kind::Watching,
                    CustomActivityKind::Competing => yapfast_discord::activity::Kind::Competing,
                    CustomActivityKind::Streaming => yapfast_discord::activity::Kind::Streaming,
                };
                Some(Activity {
                    kind,
                    name: Box::from(custom.name.trim()),
                    details: opt(&custom.details),
                    state: opt(&custom.state),
                    party: None,
                    party_id: None,
                    application_id: None,
                    start: custom
                        .show_elapsed
                        .then(|| custom.started_ms.unwrap_or(now_ms)),
                    end: None,
                    large_image: opt(&custom.large_image),
                    large_text: opt(&custom.large_text),
                    small_image: opt(&custom.small_image),
                    small_text: opt(&custom.small_text),
                    url: custom.valid_stream_url().map(Box::from),
                    link: None,
                    emoji: None,
                })
            }
            SelectedActivity::Media(track) => {
                let start_ms = track
                    .position_updated_ms
                    .unwrap_or(now_ms)
                    .saturating_sub(track.position_ms);
                let end_ms = start_ms.saturating_add(track.duration_ms);
                let player_name = track.source.as_deref().unwrap_or("Spotify");
                let is_spotify = player_name.eq_ignore_ascii_case("spotify");

                let (details, state, large_text) = if is_spotify {
                    (
                        Some(track.title.clone().into_boxed_str()),
                        Some(track.artist.clone().into_boxed_str()),
                        Some(track.album.clone().into_boxed_str()),
                    )
                } else {
                    (
                        if track.artist.is_empty() {
                            None
                        } else {
                            Some(format!("by {}", track.artist).into_boxed_str())
                        },
                        if track.album.is_empty() {
                            None
                        } else {
                            Some(format!("on {}", track.album).into_boxed_str())
                        },
                        Some(track.album.clone().into_boxed_str()),
                    )
                };

                Some(Activity {
                    kind: yapfast_discord::activity::Kind::Listening,
                    name: if is_spotify {
                        "Spotify".into()
                    } else {
                        track.title.into_boxed_str()
                    },
                    details,
                    state,
                    party: None,
                    party_id: None,
                    application_id: None,
                    start: Some(start_ms),
                    end: Some(end_ms),
                    large_image: track.thumbnail_url.map(String::into_boxed_str),
                    large_text,
                    small_image: Some("icons/volume-2.svg".into()),
                    small_text: if track.is_playing {
                        Some("Playing".into())
                    } else {
                        Some("Paused".into())
                    },
                    url: None,
                    link: track.url.map(String::into_boxed_str),
                    emoji: None,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_game_selection() {
        let mut manager = ActivityManager::new();
        let app = AppIdentity {
            id: "minecraft.exe".into(),
            display_name: "Minecraft".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 0,
            started_ms: Some(1000),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        manager.update_detected_processes(vec![app], 1000);
        let selected = manager.resolve(1000);
        match selected {
            SelectedActivity::Game(app) => assert_eq!(app.display_name, "Minecraft"),
            _ => panic!("Expected Minecraft to be selected"),
        }
    }

    #[test]
    fn three_games_simultaneous_and_selective_disable() {
        let mut manager = ActivityManager::new();
        let now = 5000;
        let v = AppIdentity {
            id: "valorant.exe".into(),
            display_name: "VALORANT".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 10,
            started_ms: Some(now - 1000),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        let m = AppIdentity {
            id: "minecraft.exe".into(),
            display_name: "Minecraft".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 5,
            started_ms: Some(now - 2000),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        let s = AppIdentity {
            id: "subnautica.exe".into(),
            display_name: "Subnautica".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 0,
            started_ms: Some(now - 3000),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        manager.update_detected_processes(vec![v, m, s], now);

        // Initially, VALORANT is top priority
        match manager.resolve(now) {
            SelectedActivity::Game(app) => assert_eq!(app.display_name, "VALORANT"),
            _ => panic!("Expected VALORANT"),
        }

        // User disables VALORANT and Minecraft
        manager.set_rule("valorant.exe", false, 10, None);
        manager.set_rule("minecraft.exe", false, 5, None);

        // Subnautica must remain the deterministic selection
        match manager.resolve(now) {
            SelectedActivity::Game(app) => assert_eq!(app.display_name, "Subnautica"),
            _ => panic!("Expected Subnautica to be selected"),
        }

        // Subnautica closes -> fallback to None
        manager.update_detected_processes(vec![], now);
        assert_eq!(manager.resolve(now), SelectedActivity::None);
    }

    #[test]
    fn global_sharing_suppression() {
        let mut manager = ActivityManager::new();
        let app = AppIdentity {
            id: "game.exe".into(),
            display_name: "Game".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 0,
            started_ms: Some(100),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        manager.update_detected_processes(vec![app], 100);
        manager.set_global_sharing(false);
        assert_eq!(manager.resolve(100), SelectedActivity::SharingDisabled);
    }

    #[test]
    fn deterministic_scenarios() {
        let mut manager = ActivityManager::new();
        for i in 1..=10 {
            let scenario = SimulatedScenario::from_index(i).unwrap();
            manager.set_simulated_scenario(Some(scenario));
            let res = manager.resolve(10_000);
            match scenario {
                SimulatedScenario::NoActivity | SimulatedScenario::AllGamesDisabled => {
                    assert_eq!(res, SelectedActivity::None)
                }
                SimulatedScenario::MusicPlaying | SimulatedScenario::MusicPaused => {
                    assert!(matches!(res, SelectedActivity::Media(_)))
                }
                _ => assert!(matches!(res, SelectedActivity::Game(_))),
            }
        }
    }

    #[test]
    fn live_media_priority_and_formatting() {
        let mut manager = ActivityManager::new();
        let now = 500_000;

        // 1. Live music from SoundCloud
        let soundcloud_track = MediaTrack {
            requires_music_rpc: false,
            title: "Bass Cannon".into(),
            artist: "Excision".into(),
            album: "X Rated".into(),
            duration_ms: 210_000,
            position_ms: 30_000,
            position_updated_ms: None,
            is_playing: true,
            thumbnail_url: None,
            thumbnail: None,
            url: None,
            source: Some("SoundCloud".into()),
            ..Default::default()
        };
        manager.set_media_track(Some(soundcloud_track));

        // When no game runs, SoundCloud media is selected
        match manager.resolve(now) {
            SelectedActivity::Media(track) => {
                assert_eq!(track.title, "Bass Cannon");
                assert_eq!(track.source.as_deref(), Some("SoundCloud"));
            }
            _ => panic!("Expected Media activity"),
        }

        #[cfg(feature = "discord")]
        {
            let act = manager.to_discord_activity(now).unwrap();
            // Distinct title and formatting without falsely claiming Spotify
            assert_eq!(&*act.name, "Bass Cannon");
            assert_eq!(act.details.as_deref(), Some("by Excision"));
            assert_eq!(act.state.as_deref(), Some("on X Rated"));
            assert_eq!(act.heading(), "Listening to Bass Cannon");
        }

        // 2. Game starts -> Game takes precedence over music
        let game = AppIdentity {
            id: "factorio.exe".into(),
            display_name: "Factorio".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 0,
            started_ms: Some(now),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        manager.update_detected_processes(vec![game], now);
        match manager.resolve(now) {
            SelectedActivity::Game(app) => assert_eq!(app.display_name, "Factorio"),
            _ => panic!("Game must take precedence over media"),
        }

        // 3. Game closes -> Music restored
        manager.update_detected_processes(vec![], now);
        match manager.resolve(now) {
            SelectedActivity::Media(track) => assert_eq!(track.title, "Bass Cannon"),
            _ => panic!("Media must be restored once game closes"),
        }

        // Paused media stays selected until the source clears it.
        let mut paused_track = manager.active_media.clone().unwrap();
        paused_track.is_playing = false;
        manager.set_media_track(Some(paused_track));
        assert!(
            matches!(manager.resolve(now), SelectedActivity::Media(track) if !track.is_playing && track.position_ms == 30_000)
        );

        // 5. Global sharing turned off -> SharingDisabled
        let mut playing_track = manager.active_media.clone().unwrap();
        playing_track.is_playing = true;
        playing_track.position_ms = 32_000;
        manager.set_media_track(Some(playing_track));
        assert!(
            matches!(manager.resolve(now), SelectedActivity::Media(track) if track.is_playing && track.position_ms == 32_000)
        );
        manager.set_media_track(None);
        assert_eq!(manager.resolve(now), SelectedActivity::None);
        manager.set_global_sharing(false);
        assert_eq!(manager.resolve(now), SelectedActivity::SharingDisabled);
    }

    #[test]
    fn unified_drag_priority_and_custom_activity_kinds() {
        let mut manager = ActivityManager::new();
        let now = 900_000;
        let game = AppIdentity {
            id: "eldenring.exe".into(),
            display_name: "Elden Ring".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 10,
            started_ms: Some(now - 5_000),
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        };
        let track = MediaTrack {
            requires_music_rpc: false,
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Hurry Up".into(),
            duration_ms: 240_000,
            position_ms: 10_000,
            position_updated_ms: Some(now),
            is_playing: true,
            thumbnail_url: None,
            thumbnail: None,
            url: None,
            source: Some("Spotify".into()),
            ..Default::default()
        };
        manager.update_detected_processes(vec![game], now);
        manager.set_media_track(Some(track));

        // Reorder media above game -> Media wins despite game running.
        manager.set_priority_order(vec!["spotify".into(), "eldenring.exe".into()]);
        assert!(matches!(
            manager.resolve(now),
            SelectedActivity::Media(ref m) if m.title == "Midnight City"
        ));

        // Enable custom activity and drag it above both -> Custom wins.
        let custom = CustomActivity {
            enabled: true,
            kind: CustomActivityKind::Streaming,
            name: "Late Night Dev".into(),
            details: "Rust + Slint".into(),
            state: "Coding".into(),
            stream_url: "https://twitch.tv/yapfast".into(),
            show_elapsed: true,
            started_ms: Some(now - 60_000),
            ..Default::default()
        };
        manager.set_custom_activity(Some(custom.clone()));
        let visible = manager.ordered_priority_ids(true);
        let custom_idx = visible
            .iter()
            .position(|id| id == CUSTOM_ACTIVITY_ID)
            .unwrap();
        manager.move_priority(custom_idx, 0, &visible);
        assert!(manager.custom_outranks_detected());
        assert!(matches!(manager.resolve(now), SelectedActivity::Custom(_)));

        // Drag game above custom -> Game wins; custom no longer outranks detected.
        let visible = manager.ordered_priority_ids(true);
        let game_idx = visible.iter().position(|id| id == "eldenring.exe").unwrap();
        manager.move_priority(game_idx, 0, &visible);
        assert!(!manager.custom_outranks_detected());
        assert!(matches!(
            manager.resolve(now),
            SelectedActivity::Game(ref g) if g.display_name == "Elden Ring"
        ));

        // Check Streaming URL validation rejects http:// and control chars.
        let bad = CustomActivity {
            enabled: true,
            kind: CustomActivityKind::Streaming,
            name: "Bad".into(),
            stream_url: "http://insecure.example".into(),
            ..Default::default()
        };
        assert_eq!(bad.valid_stream_url(), None);
        assert_eq!(custom.valid_stream_url(), Some("https://twitch.tv/yapfast"));

        // Verify all 5 kinds convert to Discord Activity variants.
        #[cfg(feature = "discord")]
        for (kind, expected) in [
            (
                CustomActivityKind::Playing,
                yapfast_discord::activity::Kind::Playing,
            ),
            (
                CustomActivityKind::Listening,
                yapfast_discord::activity::Kind::Listening,
            ),
            (
                CustomActivityKind::Watching,
                yapfast_discord::activity::Kind::Watching,
            ),
            (
                CustomActivityKind::Competing,
                yapfast_discord::activity::Kind::Competing,
            ),
            (
                CustomActivityKind::Streaming,
                yapfast_discord::activity::Kind::Streaming,
            ),
        ] {
            let item = SelectedActivity::Custom(CustomActivity {
                enabled: true,
                kind,
                name: "Test".into(),
                stream_url: "https://twitch.tv/test".into(),
                ..Default::default()
            })
            .into_discord_activity(now)
            .unwrap();
            assert_eq!(item.kind, expected);
        }

        // Disabled custom activity falls back cleanly.
        manager.set_custom_activity(Some(CustomActivity {
            enabled: false,
            ..custom
        }));
        assert!(!manager.custom_outranks_detected());
        assert!(matches!(manager.resolve(now), SelectedActivity::Game(_)));
    }
}
