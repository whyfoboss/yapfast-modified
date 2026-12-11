//! Lightweight game detection on Linux, Windows and macOS. Only executable
//! identity is refreshed; no CPU, memory, I/O, environment or thread metrics.

use crate::api::Api;
use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use tokio::sync::watch;

mod catalog;
pub mod custom_games;
mod steam;
use catalog::{Catalog, GameInfo};

const STEAM_INTERVAL: Duration = Duration::from_secs(60);
const MAX_CACHED_EXE_PATHS: usize = 64;

static DETECTED_EXE_PATHS: LazyLock<Mutex<Vec<(String, PathBuf)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn normalize_exe_lookup(text: &str) -> String {
    let trimmed = text.trim();
    let tail = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let stem = tail
        .strip_suffix(".exe")
        .or_else(|| tail.strip_suffix(".EXE"))
        .unwrap_or(tail);
    stem.to_ascii_lowercase()
}

fn record_detected_exe(path: &str, game_name: &str) {
    let candidate = Path::new(path);
    if !candidate.is_file() {
        return;
    }
    let key_game = normalize_exe_lookup(game_name);
    let key_exe = normalize_exe_lookup(path);
    if let Ok(mut map) = DETECTED_EXE_PATHS.lock() {
        for key in [key_game, key_exe] {
            if key.is_empty() {
                continue;
            }
            if let Some(pos) = map.iter().position(|(k, _)| k == &key) {
                map[pos].1 = candidate.to_path_buf();
            } else {
                if map.len() >= MAX_CACHED_EXE_PATHS {
                    map.remove(0);
                }
                map.push((key, candidate.to_path_buf()));
            }
        }
    }
}

/// Returns a recently seen local executable path matching an app id or name.
pub fn executable_path(id_or_name: &str) -> Option<PathBuf> {
    let direct = Path::new(id_or_name.trim());
    if direct.is_file() {
        return Some(direct.to_path_buf());
    }
    let key = normalize_exe_lookup(id_or_name);
    if key.is_empty() {
        return None;
    }
    DETECTED_EXE_PATHS
        .lock()
        .ok()
        .and_then(|map| {
            map.iter()
                .rev()
                .find(|(k, _)| k == &key)
                .map(|(_, p)| p.clone())
        })
        .filter(|path| path.is_file())
}

/// How often the running processes are looked at: every 3 seconds, or
/// every half second against the test server, where detection runs only
/// for tests that ask for it, so they don't wait out the scans.
fn interval() -> Duration {
    if crate::client::test_server().is_some() {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(3)
    }
}

fn scan_trigger() -> &'static tokio::sync::Notify {
    static TRIGGER: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    TRIGGER.get_or_init(tokio::sync::Notify::new)
}

/// Wakes automatic game detection immediately (e.g. when the foreground window changes).
pub fn trigger_scan() {
    scan_trigger().notify_one();
}

fn obs_channel() -> &'static watch::Sender<bool> {
    static OBS: std::sync::OnceLock<watch::Sender<bool>> = std::sync::OnceLock::new();
    OBS.get_or_init(|| watch::channel(false).0)
}

/// Subscribes to whether streaming software (OBS / Streamlabs / XSplit) is running.
pub fn subscribe_obs_running() -> watch::Receiver<bool> {
    obs_channel().subscribe()
}

/// Returns whether streaming software was detected on the last scan.
pub fn is_obs_running() -> bool {
    *obs_channel().borrow()
}

fn is_streaming_exe(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "obs64.exe"
            | "obs32.exe"
            | "obs.exe"
            | "obs"
            | "streamlabs obs.exe"
            | "streamlabs desktop.exe"
            | "xsplit.broadcaster.exe"
    )
}

/// Standalone lightweight check for running streaming software (used when
/// game detection is disabled or Discord is unlinked).
pub fn scan_streaming_software() -> bool {
    if !sysinfo::IS_SUPPORTED_SYSTEM {
        return false;
    }
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().without_tasks(),
    );
    let running = system
        .processes()
        .values()
        .any(|proc| is_streaming_exe(&proc.name().to_string_lossy()));
    obs_channel().send_if_modified(|prev| {
        if *prev == running {
            false
        } else {
            *prev = running;
            true
        }
    });
    running
}

/// A currently running real game eligible to display the in-game voice overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOverlayGame {
    pub pid: u32,
    pub name: Box<str>,
    pub exe_path: Option<Box<str>>,
}

static ACTIVE_DISCORD_DETECTORS: AtomicUsize = AtomicUsize::new(0);

fn discord_detector_notify() -> &'static tokio::sync::Notify {
    static NOTIFY: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    NOTIFY.get_or_init(tokio::sync::Notify::new)
}

struct DiscordDetectorGuard;

impl DiscordDetectorGuard {
    fn enter() -> Self {
        ACTIVE_DISCORD_DETECTORS.fetch_add(1, Ordering::AcqRel);
        discord_detector_notify().notify_waiters();
        Self
    }
}

impl Drop for DiscordDetectorGuard {
    fn drop(&mut self) {
        ACTIVE_DISCORD_DETECTORS.fetch_sub(1, Ordering::AcqRel);
        discord_detector_notify().notify_waiters();
    }
}

fn overlay_games_channel() -> &'static watch::Sender<Arc<[ActiveOverlayGame]>> {
    static OVERLAY_GAMES: std::sync::OnceLock<watch::Sender<Arc<[ActiveOverlayGame]>>> =
        std::sync::OnceLock::new();
    OVERLAY_GAMES.get_or_init(|| watch::channel(Arc::from([])).0)
}

fn publish_overlay_games(games: &[ActiveOverlayGame]) {
    overlay_games_channel().send_if_modified(|prev| {
        if prev.as_ref() == games {
            false
        } else {
            *prev = Arc::from(games);
            true
        }
    });
}

/// Subscribes to currently running real games eligible for the in-game voice overlay.
pub fn subscribe_overlay_games() -> watch::Receiver<Arc<[ActiveOverlayGame]>> {
    overlay_games_channel().subscribe()
}

/// Returns the currently running real games eligible for the in-game voice overlay.
pub fn active_overlay_games() -> Arc<[ActiveOverlayGame]> {
    overlay_games_channel().borrow().clone()
}

/// Starts a lightweight local game-detection fallback for the voice overlay.
///
/// Sleeps completely idle when `wanted` is `false` or when Discord's main
/// game detector (`start`) is already active, so there are zero duplicate scans.
/// Only when `wanted` is `true` and Discord game detection is inactive (for
/// example when Discord game status sharing is turned off or unlinked) does it
/// scan locally using the cached game catalog, Steam manifests, and custom games.
pub fn start_overlay_monitor(mut wanted: watch::Receiver<bool>) {
    tokio::spawn(async move {
        let disabled = std::env::var_os("YAPFAST_DISCORD_GAME_DETECTION").is_some_and(|v| v == "0")
            || crate::client::test_server().is_some();
        if disabled || !sysinfo::IS_SUPPORTED_SYSTEM {
            return;
        }
        loop {
            if !*wanted.borrow_and_update() {
                if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) == 0 {
                    publish_overlay_games(&[]);
                }
                if wanted.changed().await.is_err() {
                    return;
                }
                continue;
            }
            if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) > 0 {
                let notified = discord_detector_notify().notified();
                tokio::pin!(notified);
                tokio::select! {
                    changed = wanted.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = &mut notified => {}
                }
                continue;
            }
            if run_overlay_local(&mut wanted).await.is_err() {
                return;
            }
        }
    });
}

async fn run_overlay_local(wanted: &mut watch::Receiver<bool>) -> Result<()> {
    let custom = std::env::var_os("YAPFAST_DISCORD_GAMES_FILE").map(PathBuf::from);
    let cache = std::env::var_os("YAPFAST_DISCORD_GAMES_CACHE")
        .map(PathBuf::from)
        .or_else(crate::cache::games_file);
    let path = custom.or(cache);
    let initial = tokio::task::spawn_blocking(move || {
        path.as_ref()
            .and_then(|p| Catalog::read(p).ok())
            .unwrap_or_default()
    })
    .await?;
    let mut detector = Detector::new(initial, steam::roots());
    let mut custom_games = custom_games::subscribe();
    detector.set_executables(&custom_games.borrow_and_update());
    let mut disabled = custom_games::subscribe_disabled();
    detector.set_disabled(&disabled.borrow_and_update());
    let mut ticks = tokio::time::interval(interval());
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut exit_checks = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    exit_checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let trigger_debounce = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(trigger_debounce);
    let mut trigger_pending = false;
    loop {
        if !*wanted.borrow() || ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) > 0 {
            if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) == 0 {
                publish_overlay_games(&[]);
            }
            return Ok(());
        }
        let detector_started = discord_detector_notify().notified();
        tokio::pin!(detector_started);
        tokio::select! {
            biased;
            changed = wanted.changed() => {
                if changed.is_err() {
                    if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) == 0 {
                        publish_overlay_games(&[]);
                    }
                    return Err(anyhow::anyhow!("overlay monitor channel closed"));
                }
                if !*wanted.borrow_and_update() {
                    if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) == 0 {
                        publish_overlay_games(&[]);
                    }
                    return Ok(());
                }
            }
            () = &mut detector_started => {
                if ACTIVE_DISCORD_DETECTORS.load(Ordering::Acquire) > 0 {
                    return Ok(());
                }
            }
            result = custom_games.changed() => {
                if result.is_err() { return Ok(()); }
                detector.set_executables(&custom_games.borrow_and_update());
                ticks.reset_immediately();
            }
            result = disabled.changed() => {
                if result.is_err() { return Ok(()); }
                detector.set_disabled(&disabled.borrow_and_update());
                ticks.reset_immediately();
            }
            _ = scan_trigger().notified() => {
                if !trigger_pending {
                    trigger_debounce
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_millis(150));
                    trigger_pending = true;
                }
            }
            _ = &mut trigger_debounce, if trigger_pending => {
                trigger_pending = false;
                ticks.reset_immediately();
            }
            _ = exit_checks.tick(), if detector.has_active() => {
                let scanned = tokio::task::spawn_blocking(move || {
                    let ended = detector.check_active_exit();
                    (detector, ended)
                }).await?;
                detector = scanned.0;
                if scanned.1 {
                    publish_overlay_games(detector.overlay_games());
                    ticks.reset_immediately();
                }
            }
            _ = ticks.tick() => {
                trigger_pending = false;
                let scanned = tokio::task::spawn_blocking(move || {
                    let _ = detector.scan(crate::service::now_ms());
                    detector
                }).await?;
                detector = scanned;
                publish_overlay_games(detector.overlay_games());
            }
        }
    }
}

pub(crate) fn start(api: Arc<Api>) -> watch::Receiver<Option<Arc<Value>>> {
    let (shown, receiver) = watch::channel(None);
    tokio::spawn(async move {
        let custom = std::env::var_os("YAPFAST_DISCORD_GAMES_FILE").map(PathBuf::from);
        let isolated_cache = std::env::var_os("YAPFAST_DISCORD_GAMES_CACHE").is_some();
        let disabled = std::env::var_os("YAPFAST_DISCORD_GAME_DETECTION").is_some_and(|v| v == "0")
            || (crate::client::test_server().is_some() && custom.is_none() && !isolated_cache);
        if disabled || !sysinfo::IS_SUPPORTED_SYSTEM {
            shown.closed().await;
            return;
        }
        let _guard = DiscordDetectorGuard::enter();
        if let Err(error) = run(api, custom, &shown, custom_games::subscribe()).await {
            tracing::warn!(%error, "automatic game detection stopped");
        }
        shown.send_replace(None);
        publish_overlay_games(&[]);
    });
    receiver
}

async fn run(
    api: Arc<Api>,
    custom: Option<PathBuf>,
    shown: &watch::Sender<Option<Arc<Value>>>,
    mut custom_games: watch::Receiver<Vec<custom_games::CustomGame>>,
) -> Result<()> {
    let cache = std::env::var_os("YAPFAST_DISCORD_GAMES_CACHE")
        .map(PathBuf::from)
        .or_else(crate::cache::games_file);
    let path = custom.clone().or_else(|| cache.clone());
    let (initial, age) = tokio::task::spawn_blocking(move || {
        let age = path.as_deref().and_then(catalog::age);
        let catalog = path.as_ref().and_then(|p| match Catalog::read(p) {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                tracing::debug!(%error, "no cached game catalogue");
                None
            }
        });
        let age = age.filter(|_| catalog.is_some());
        (catalog.unwrap_or_default(), age)
    })
    .await?;
    let mut detector = Detector::new(initial, steam::roots());
    detector.set_executables(&custom_games.borrow_and_update());
    let mut disabled = custom_games::subscribe_disabled();
    detector.set_disabled(&disabled.borrow_and_update());
    let mut ticks = tokio::time::interval(interval());
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // A list from the cache is asked for again once it's a day old, and
    // comes again only if it changed.
    let mut exit_checks = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    exit_checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut cached = age.is_some();
    let mut due = custom.is_none() && age.is_none_or(|age| age >= catalog::MAX_AGE);
    let mut refresh = Box::pin(catalog::refresh(&api, cache.clone(), cached));
    let mut next_refresh =
        Instant::now() + age.map_or(catalog::MAX_AGE, |age| catalog::MAX_AGE.saturating_sub(age));
    let trigger_debounce = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(trigger_debounce);
    let mut trigger_pending = false;
    loop {
        tokio::select! {
            biased;
            () = shown.closed() => return Ok(()),
            result = custom_games.changed() => {
                if result.is_err() { return Ok(()); }
                detector.set_executables(&custom_games.borrow_and_update());
                ticks.reset_immediately();
            }
            result = disabled.changed() => {
                if result.is_err() { return Ok(()); }
                detector.set_disabled(&disabled.borrow_and_update());
                ticks.reset_immediately();
            }
            result = &mut refresh, if due => {
                let success = result.is_ok();
                match result {
                    Ok(catalog::Refreshed::New(catalog)) => {
                        detector.replace_catalog(catalog);
                        cached = true;
                    }
                    Ok(catalog::Refreshed::Unchanged) => {}
                    Err(error) => tracing::warn!(%error, "could not refresh game catalogue; using cache"),
                }
                due = false;
                next_refresh = Instant::now() + if success { catalog::MAX_AGE } else { Duration::from_secs(3600) };
            }
            _ = scan_trigger().notified() => {
                if !trigger_pending {
                    trigger_debounce
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_millis(150));
                    trigger_pending = true;
                }
            }
            _ = &mut trigger_debounce, if trigger_pending => {
                trigger_pending = false;
                ticks.reset_immediately();
            }
            _ = exit_checks.tick(), if detector.has_active() => {
                let scanned = tokio::task::spawn_blocking(move || {
                    let ended = detector.check_active_exit();
                    (detector, ended)
                }).await?;
                detector = scanned.0;
                if scanned.1 {
                    publish_overlay_games(detector.overlay_games());
                    ticks.reset_immediately();
                }
            }
            _ = ticks.tick() => {
                trigger_pending = false;
                if custom.is_none() && !due && Instant::now() >= next_refresh {
                    refresh = Box::pin(catalog::refresh(&api, cache.clone(), cached));
                    due = true;
                }
                let scanned = tokio::task::spawn_blocking(move || {
                    let activity = detector.scan(crate::service::now_ms());
                    (detector, activity)
                }).await?;
                detector = scanned.0;
                publish_overlay_games(detector.overlay_games());
                shown.send_if_modified(|previous| {
                    if *previous == scanned.1 { false } else { *previous = scanned.1; true }
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    pid: u32,
    started: u64,
}

struct Known {
    started: u64,
    fingerprint: u64,
    game: Option<Arc<GameInfo>>,
    exe_path: Option<Box<str>>,
    generation: u64,
}

struct Found {
    identity: Identity,
    game: Arc<GameInfo>,
}

struct Active {
    found: Found,
    missed: u8,
    exit_misses: u8,
    activity: Arc<Value>,
}

#[derive(Default)]
struct Selection {
    active: Option<Active>,
}

impl Selection {
    fn update(
        &mut self,
        candidates: impl IntoIterator<Item = Found>,
        now_ms: u64,
    ) -> Option<Arc<Value>> {
        let mut current_found = false;
        let next = candidates
            .into_iter()
            .inspect(|found| {
                current_found |= self.active.as_ref().is_some_and(|active| {
                    found.identity == active.found.identity && found.game == active.found.game
                });
            })
            .max_by_key(|f| (f.identity.started, f.identity.pid));
        if let Some(active) = &mut self.active {
            if current_found {
                active.missed = 0;
                active.exit_misses = 0;
                return Some(active.activity.clone());
            }
            active.missed += 1;
            if active.missed < 2 {
                return Some(active.activity.clone());
            }
        }
        self.active = next.map(|found| {
            let started = found
                .identity
                .started
                .checked_mul(1000)
                .filter(|t| *t > 0 && *t <= now_ms)
                .unwrap_or(now_ms);
            let mut value = json!({"type":0,"name":found.game.name,"timestamps":{"start":started}});
            if let Some(id) = &found.game.id {
                value["application_id"] = json!(id.to_string());
            }
            Active {
                found,
                missed: 0,
                exit_misses: 0,
                activity: Arc::new(value),
            }
        });
        self.active.as_ref().map(|active| active.activity.clone())
    }
}

struct Detector {
    /// How many processes the last scan saw.
    seen: usize,
    /// Reused across scans so `UpdateKind::OnlyIfNotSet` avoids re-querying
    /// unchanged process tokens/SIDs on every tick.
    system: System,
    catalog: Catalog,
    steam: steam::Steam,
    steam_roots: Vec<PathBuf>,
    next_steam: Instant,
    known: HashMap<u32, Known>,
    selection: Selection,
    overlay_games: Vec<ActiveOverlayGame>,
    overlay_misses: u8,
    generation: u64,
    executables: Vec<(String, Arc<GameInfo>)>,
    disabled: Vec<String>,
    builtin_fallbacks: bool,
}

fn custom_match(
    entries: &[(String, Arc<GameInfo>)],
    path: &str,
    windows: bool,
) -> Option<Arc<GameInfo>> {
    if entries.is_empty() {
        return None;
    }
    let normalize = |s: &str| {
        let mut path = s.replace('\\', "/").to_lowercase();
        if path.starts_with("//?/unc/") {
            path.replace_range(..8, "//");
        } else if path.starts_with("//?/") {
            path.drain(..4);
        }
        path
    };
    let actual = if windows {
        std::borrow::Cow::Owned(normalize(path))
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    entries.iter().find_map(|(executable, game)| {
        let expected = if windows {
            std::borrow::Cow::Owned(normalize(executable))
        } else {
            std::borrow::Cow::Borrowed(executable.as_str())
        };
        let matches = if expected.contains('/') {
            expected == actual
        } else {
            actual.rsplit('/').next() == Some(expected.as_ref())
        };
        matches.then(|| game.clone())
    })
}

fn fingerprint(process: &sysinfo::Process) -> u64 {
    let mut hash = DefaultHasher::new();
    process.name().hash(&mut hash);
    process.exe().hash(&mut hash);
    hash.finish()
}

fn is_wine(process: &sysinfo::Process) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let name = process
        .exe()
        .and_then(|path| path.file_name())
        .unwrap_or_else(|| process.name())
        .to_string_lossy();
    name.starts_with("wine")
        || process
            .name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(".exe")
}

fn normalize_blacklist_path(path: &str) -> String {
    let mut normalized = path.replace('\\', "/").to_lowercase();
    if normalized.starts_with("//?/unc/") {
        normalized.replace_range(..8, "//");
    } else if normalized.starts_with("//?/") {
        normalized.drain(..4);
    }
    normalized
}

fn path_basename(normalized: &str) -> &str {
    normalized.rsplit('/').next().unwrap_or(normalized)
}

fn is_java_runtime(path: &str) -> bool {
    let file = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    matches!(file.as_str(), "javaw.exe" | "java.exe" | "javaw" | "java")
}

/// Recognizes Minecraft Java launched via Official Minecraft, Prism, MultiMC,
/// Modrinth, CurseForge, or TLauncher, as well as Minecraft Bedrock.
///
/// Rejects launcher GUIs themselves (such as TLauncher's launcher JVM) and
/// non-Minecraft Java tools.
fn minecraft_match(path: &str, args: &[std::ffi::OsString]) -> Option<Arc<GameInfo>> {
    let file = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    if file == "minecraft.windows.exe" {
        return Some(Arc::new(GameInfo {
            id: None,
            name: "Minecraft".into(),
        }));
    }
    if !is_java_runtime(path) || args.is_empty() {
        return None;
    }
    let mut has_client_entry = false;
    let mut has_game_dir = false;
    let mut has_asset_index = false;
    let mut has_mc_hint = false;
    let mut is_tlauncher_gui = false;

    for raw in args {
        let arg = raw.to_string_lossy().to_ascii_lowercase();
        if arg == "--gamedir" || arg.starts_with("--gamedir=") {
            has_game_dir = true;
        }
        if arg == "--assetindex" || arg.starts_with("--assetindex=") {
            has_asset_index = true;
        }
        if arg.contains("org.tlauncher.tlauncher.rmo.tlauncher") {
            is_tlauncher_gui = true;
        }
        if arg.contains("net.minecraft.client.main.main")
            || arg.contains("net.minecraft.launchwrapper.launch")
            || arg.contains("org.prismlauncher.entrypoint")
            || arg.contains("org.multimc.entrypoint")
            || arg.contains("net.fabricmc.loader.impl.launch.knot.knotclient")
            || arg.contains("org.quiltmc.loader.impl.launch.knot.knotclient")
            || arg.contains("cpw.mods.bootstraplauncher.bootstraplauncher")
            || arg.contains("cpw.mods.modlauncher.launcher")
            || arg.contains("net.neoforged.fml.startupclient")
        {
            has_client_entry = true;
        }
        if arg.contains("lwjgl")
            || arg.contains("net.minecraft")
            || arg.contains("com.mojang")
            || arg.contains("minecraft")
            || arg.contains("prismlauncher")
            || arg.contains("multimc")
            || arg.contains("modrinth")
            || arg.contains("curseforge")
        {
            has_mc_hint = true;
        }
    }

    if has_client_entry || (!is_tlauncher_gui && has_game_dir && (has_asset_index || has_mc_hint)) {
        Some(Arc::new(GameInfo {
            id: None,
            name: "Minecraft".into(),
        }))
    } else {
        None
    }
}

/// Lightweight fallback for well-known unambiguous game executables when
/// neither Discord's cached game catalogue nor Steam manifests have loaded yet
/// (for example on a cold start before catalog sync or non-Steam installs).
fn known_game_fallback(path: &str) -> Option<Arc<GameInfo>> {
    let file = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    let name = match file.as_str() {
        "dota2.exe" => "Dota 2",
        "cs2.exe" => "Counter-Strike 2",
        "csgo.exe" => "Counter-Strike: Global Offensive",
        "subnautica.exe" => "Subnautica",
        "subnauticazero.exe" => "Subnautica: Below Zero",
        "robloxplayerbeta.exe" => "Roblox",
        "fortniteclient-win64-shipping.exe" => "Fortnite",
        "fnaf9-win64-shipping.exe" => "Five Nights at Freddy's: Security Breach",
        "valorant-win64-shipping.exe" => "VALORANT",
        "league of legends.exe" => "League of Legends",
        "r5apex.exe" | "r5apex_dx12.exe" => "Apex Legends",
        "overwatch.exe" => "Overwatch 2",
        "genshinimpact.exe" => "Genshin Impact",
        "gta5.exe" | "gta5_enhanced.exe" => "Grand Theft Auto V",
        "cyberpunk2077.exe" => "Cyberpunk 2077",
        "eldenring.exe" => "Elden Ring",
        "baldursgate3.exe" | "bg3.exe" | "bg3_dx11.exe" => "Baldur's Gate 3",
        "rustclient.exe" => "Rust",
        "deadlock.exe" => "Deadlock",
        _ => return None,
    };
    Some(Arc::new(GameInfo {
        id: None,
        name: name.into(),
    }))
}

/// Explicit blacklist of non-game applications that must NEVER trigger the
/// in-game voice overlay (Wallpaper Engine, browsers, OBS/ShareX/capture tools,
/// Discord/Yapfast/chat apps, Windows system processes, and launcher GUIs).
///
/// Game processes launched by launchers (e.g., `javaw.exe` for Minecraft via
/// Official, Prism, MultiMC, Modrinth, CurseForge, or TLauncher) are NOT blocked.
pub fn is_overlay_blacklisted(path: Option<&str>, name: &str) -> bool {
    let lower_name = name.trim().to_ascii_lowercase();
    if custom_games::activity_key(name) == "wallpaper engine"
        || lower_name == "wallpaper engine"
        || crate::activity::browser_media_source(name)
        || matches!(
            lower_name.as_str(),
            "obs"
                | "obs studio"
                | "streamlabs"
                | "streamlabs obs"
                | "streamlabs desktop"
                | "xsplit"
                | "sharex"
                | "medal"
                | "overwolf"
                | "nvidia overlay"
                | "geforce experience"
                | "discord"
                | "discord ptb"
                | "discord canary"
                | "yapfast"
                | "vesktop"
                | "telegram"
                | "ayugram"
                | "viber"
                | "microsoft teams"
                | "slack"
                | "skype"
                | "windows explorer"
                | "task manager"
                | "windows terminal"
                | "powershell"
                | "command prompt"
                | "steam"
                | "epic games launcher"
                | "riot client"
                | "battle.net"
                | "ea app"
                | "ubisoft connect"
                | "gog galaxy"
                | "minecraft launcher"
                | "prism launcher"
                | "multimc"
                | "modrinth app"
                | "curseforge"
                | "tlauncher"
        )
    {
        return true;
    }

    let Some(raw_path) = path else {
        return false;
    };
    let norm = normalize_blacklist_path(raw_path);
    let file = path_basename(&norm);

    if ignored(raw_path) || is_streaming_exe(file) {
        return true;
    }

    // Wallpaper Engine (any executable or launcher inside its folder, or its known binaries).
    if norm.contains("/wallpaper_engine/")
        || norm.starts_with("wallpaper_engine/")
        || norm.contains("/wallpaper engine/")
        || norm.starts_with("wallpaper engine/")
        || matches!(
            file,
            "wallpaper32.exe"
                | "wallpaper64.exe"
                | "webwallpaper32.exe"
                | "wallpaperui.exe"
                | "ui32.exe"
                | "ui64.exe"
                | "wallpaper32"
                | "wallpaper64"
                | "webwallpaper32"
                | "wallpaperui"
        )
    {
        return true;
    }

    // Windows system directory executables (never UWP games in Program Files/WindowsApps).
    if norm.contains(":/windows/") {
        return true;
    }

    // Discord / Yapfast updater helpers.
    if file == "update.exe" && (norm.contains("/discord") || norm.contains("/yapfast")) {
        return true;
    }

    // Browsers, capture utilities, chat clients, Windows system utilities, and launcher GUIs.
    // Note: `javaw.exe`/`java.exe` are deliberately excluded so Minecraft launched by any
    // launcher (Official, Prism, MultiMC, Modrinth, CurseForge, TLauncher) works cleanly.
    matches!(
        file,
        // Browsers
        "chrome.exe"
            | "chrome"
            | "chromium.exe"
            | "chromium"
            | "msedge.exe"
            | "msedge"
            | "msedgewebview2.exe"
            | "firefox.exe"
            | "firefox"
            | "brave.exe"
            | "brave"
            | "opera.exe"
            | "opera_gx.exe"
            | "opera"
            | "vivaldi.exe"
            | "vivaldi"
            | "waterfox.exe"
            | "librewolf.exe"
            | "arc.exe"
            | "zen.exe"
            | "yandex.exe"
            | "browser.exe"
            | "tor.exe"
            | "iexplore.exe"
            | "floorp.exe"
            | "thorium.exe"
            | "palemoon.exe"
            // Capture / screenshot / overlay utilities
            | "sharex.exe"
            | "lightshot.exe"
            | "greenshot.exe"
            | "snippingtool.exe"
            | "screenclippinghost.exe"
            | "nvcontainer.exe"
            | "nvidia share.exe"
            | "nvidia overlay.exe"
            | "geforce experience.exe"
            | "medal.exe"
            | "medalencoder.exe"
            | "overwolf.exe"
            | "overwolfbrowser.exe"
            | "fraps.exe"
            | "bandicam.exe"
            | "action.exe"
            | "bandicut.exe"
            | "flameshot.exe"
            | "gyazo.exe"
            | "picpick.exe"
            // Discord / Yapfast / chat clients
            | "discord.exe"
            | "discordptb.exe"
            | "discordcanary.exe"
            | "discorddevelopment.exe"
            | "discord"
            | "yapfast.exe"
            | "yapfast"
            | "vesktop.exe"
            | "vesktop"
            | "armcord.exe"
            | "telegram.exe"
            | "ayugram.exe"
            | "viber.exe"
            | "teams.exe"
            | "ms-teams.exe"
            | "slack.exe"
            | "skype.exe"
            | "element.exe"
            | "teamspeak.exe"
            | "ts3client_win64.exe"
            | "ts3client_win32.exe"
            | "mumble.exe"
            // Windows system & desktop utilities
            | "explorer.exe"
            | "dwm.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "winlogon.exe"
            | "services.exe"
            | "lsass.exe"
            | "svchost.exe"
            | "sihost.exe"
            | "taskhostw.exe"
            | "taskmgr.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "searchui.exe"
            | "startmenuexperiencehost.exe"
            | "shellexperiencehost.exe"
            | "applicationframehost.exe"
            | "runtimebroker.exe"
            | "textinputhost.exe"
            | "ctfmon.exe"
            | "conhost.exe"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "windowsterminal.exe"
            | "wt.exe"
            | "rundll32.exe"
            | "dllhost.exe"
            | "msiexec.exe"
            | "smartscreen.exe"
            | "lockapp.exe"
            | "logonui.exe"
            | "audiodg.exe"
            | "fontdrvhost.exe"
            | "spoolsv.exe"
            | "systemsettings.exe"
            | "mmc.exe"
            | "regedit.exe"
            | "notepad.exe"
            | "calc.exe"
            | "calculatorapp.exe"
            | "mspaint.exe"
            | "mstsc.exe"
            | "widgets.exe"
            | "widgetservice.exe"
            | "phoneexperiencehost.exe"
            | "windhawk.exe"
            | "parsec.exe"
            | "parsecd.exe"
            // Standalone launcher GUIs (not the games they launch)
            | "epicgameslauncher.exe"
            | "epicwebhelper.exe"
            | "riotclientservices.exe"
            | "riotclientux.exe"
            | "riotclientuxrender.exe"
            | "battle.net.exe"
            | "agent.exe"
            | "eadesktop.exe"
            | "eabackgroundservice.exe"
            | "upc.exe"
            | "ubisoftconnect.exe"
            | "gog galaxy.exe"
            | "galaxyclient.exe"
            | "minecraftlauncher.exe"
            | "prismlauncher.exe"
            | "multimc.exe"
            | "modrinth app.exe"
            | "curseforge.exe"
            | "tlauncher.exe"
    )
}

fn ignored(path: &str) -> bool {
    let file = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    matches!(
        file.as_str(),
        "steam"
            | "steam.exe"
            | "steamwebhelper"
            | "steamwebhelper.exe"
            | "wine"
            | "wine64"
            | "wine-preloader"
            | "wine64-preloader"
            | "wineserver"
            | "crashpad_handler"
            | "crashpad_handler.exe"
            | "unitycrashhandler64.exe"
            | "unitycrashhandler32.exe"
            | "explorer.exe"
            | "services.exe"
            | "winedevice.exe"
            | "rundll32.exe"
            | "conhost.exe"
            | "start.exe"
    ) || file.starts_with("easyanticheat")
        || file.starts_with("eac_launcher")
        || file.starts_with("battleye")
        || file.starts_with("beservice")
}

fn wine_executable(args: &[std::ffi::OsString]) -> Option<String> {
    args.iter()
        .map(|arg| arg.to_string_lossy())
        .find_map(|arg| {
            let path = arg.trim_matches('"');
            (!path.starts_with('-') && path.to_ascii_lowercase().ends_with(".exe"))
                .then(|| path.to_owned())
        })
}

impl Detector {
    fn new(catalog: Catalog, steam_roots: Vec<PathBuf>) -> Self {
        // sysinfo normally caches an open /proc/<pid>/stat fd for each process.
        // Detection runs infrequently, so keep no such per-process file handles.
        #[cfg(target_os = "linux")]
        sysinfo::set_open_files_limit(0);
        Self {
            seen: 0,
            system: System::new(),
            catalog,
            steam: steam::Steam::default(),
            steam_roots,
            next_steam: Instant::now(),
            known: HashMap::new(),
            selection: Selection::default(),
            overlay_games: Vec::new(),
            overlay_misses: 0,
            generation: 0,
            executables: Vec::new(),
            disabled: Vec::new(),
            builtin_fallbacks: true,
        }
    }

    #[cfg(test)]
    fn without_builtin_fallbacks(mut self) -> Self {
        self.builtin_fallbacks = false;
        self
    }

    fn has_active(&self) -> bool {
        self.selection.active.is_some() || !self.overlay_games.is_empty()
    }

    fn overlay_games(&self) -> &[ActiveOverlayGame] {
        &self.overlay_games
    }

    fn replace_catalog(&mut self, catalog: Catalog) {
        self.catalog = catalog;
        self.generation = self.generation.wrapping_add(1);
        // Steam's games are looked up again in the new catalogue.
        self.steam = steam::Steam::default();
        self.next_steam = Instant::now();
    }

    fn set_executables(&mut self, entries: &[custom_games::CustomGame]) {
        self.executables = entries
            .iter()
            .filter(|game| !game.executable.trim().is_empty() && !game.name.trim().is_empty())
            .map(|game| {
                (
                    game.executable.trim().to_owned(),
                    Arc::new(GameInfo {
                        id: None,
                        name: game.name.trim().into(),
                    }),
                )
            })
            .collect();
        self.generation = self.generation.wrapping_add(1);
        self.selection = Selection::default();
        self.overlay_games.clear();
        self.overlay_misses = 0;
    }

    fn set_disabled(&mut self, names: &[String]) {
        self.disabled = names.to_vec();
        if self
            .selection
            .active
            .as_ref()
            .is_some_and(|active| custom_games::is_disabled(names, &active.found.game.name))
        {
            self.selection.active = None;
        }
        // NOTE: Disabling a game in Discord Activity rules only hides it from
        // Discord Rich Presence status; real games remain eligible for the
        // in-game voice overlay unless rejected by `is_overlay_blacklisted`.
    }

    /// A cheap check of the displayed game and active overlay games between full catalogue scans.
    fn check_active_exit(&mut self) -> bool {
        let mut pids: Vec<sysinfo::Pid> = Vec::new();
        if let Some(active) = self.selection.active.as_ref() {
            pids.push(sysinfo::Pid::from_u32(active.found.identity.pid));
        }
        for game in &self.overlay_games {
            let pid = sysinfo::Pid::from_u32(game.pid);
            if !pids.contains(&pid) {
                pids.push(pid);
            }
        }
        if pids.is_empty() {
            return false;
        }
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&pids),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );

        let mut ended = false;
        if let Some(active) = self.selection.active.as_mut() {
            let identity = active.found.identity;
            let pid = sysinfo::Pid::from_u32(identity.pid);
            if self.system.process(pid).is_some_and(|process| {
                let started = process.start_time();
                started == 0 || identity.started == 0 || started == identity.started
            }) {
                active.exit_misses = 0;
            } else {
                // A process snapshot can miss a live process. Confirm its absence
                // before clearing the activity and looking for a replacement.
                active.exit_misses += 1;
                if active.exit_misses >= 2 {
                    self.selection.active = None;
                    ended = true;
                }
            }
        }

        if !self.overlay_games.is_empty() {
            let any_alive = self.overlay_games.iter().any(|game| {
                self.system
                    .process(sysinfo::Pid::from_u32(game.pid))
                    .is_some()
            });
            if any_alive {
                self.overlay_misses = 0;
            } else {
                self.overlay_misses += 1;
                if self.overlay_misses >= 2 {
                    self.overlay_games.clear();
                    self.overlay_misses = 0;
                    ended = true;
                }
            }
        }

        ended
    }

    fn scan(&mut self, now_ms: u64) -> Option<Arc<Value>> {
        if Instant::now() >= self.next_steam {
            if let Some(steam) = steam::Steam::load(&self.steam_roots, &self.catalog, &self.steam) {
                self.steam = steam;
                self.generation = self.generation.wrapping_add(1);
            }
            self.next_steam = Instant::now() + STEAM_INTERVAL;
        }
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                // A launcher can exec() a game with the same PID/start time.
                // One executable lookup per scan avoids stale sysinfo paths.
                .with_exe(UpdateKind::Always)
                .with_user(UpdateKind::OnlyIfNotSet),
        );
        // Populates streaming-software detection at zero extra scan cost.
        let obs_running = self
            .system
            .processes()
            .values()
            .any(|proc| is_streaming_exe(&proc.name().to_string_lossy()));
        obs_channel().send_if_modified(|prev| {
            if *prev == obs_running {
                false
            } else {
                *prev = obs_running;
                true
            }
        });
        let me = sysinfo::get_current_pid()
            .ok()
            .and_then(|pid| self.system.process(pid))
            .and_then(|p| p.user_id())
            .cloned();
        // Fetch command lines only for new Wine processes or catalogue rules
        // that explicitly require arguments. Never read process environments.
        let arguments: Vec<_> = self
            .system
            .processes()
            .iter()
            .filter_map(|(pid, process)| {
                if me
                    .as_ref()
                    .zip(process.user_id())
                    .is_some_and(|(me, other)| me != other)
                {
                    return None;
                }
                let known = self.known.get(&pid.as_u32());
                let changed = known.is_none_or(|known| {
                    known.started != process.start_time()
                        || known.fingerprint != fingerprint(process)
                });
                // Warm scans do no name normalization or catalogue lookup for
                // unchanged processes. A new catalogue can introduce an
                // argument-dependent rule for an already running executable.
                if !changed && known.is_some_and(|known| known.generation == self.generation) {
                    return None;
                }
                let needs = is_wine(process)
                    || process.exe().is_some_and(|path| {
                        let text = path.to_string_lossy();
                        is_java_runtime(&text) || self.catalog.needs_arguments(&text)
                    });
                needs.then_some(*pid)
            })
            .collect();
        if !arguments.is_empty() {
            self.system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&arguments),
                false,
                ProcessRefreshKind::nothing()
                    .without_tasks()
                    .with_cmd(UpdateKind::Always)
                    .with_cwd(UpdateKind::Always),
            );
        }
        self.known.retain(|pid, _| {
            self.system
                .process(sysinfo::Pid::from_u32(*pid))
                .is_some_and(|process| {
                    me.as_ref()
                        .zip(process.user_id())
                        .is_none_or(|(me, other)| me == other)
                })
        });
        // The processes new or changed since the last scan, and what each
        // runs: for Wine, the Windows program in its command line.
        let mut due = Vec::new();
        self.seen = self.system.processes().len();
        for (pid, process) in self.system.processes() {
            if me
                .as_ref()
                .zip(process.user_id())
                .is_some_and(|(me, other)| me != other)
            {
                continue;
            }
            let started = process.start_time();
            let fingerprint = fingerprint(process);
            let unchanged = self.known.get(&pid.as_u32()).is_some_and(|known| {
                known.started == started
                    && known.fingerprint == fingerprint
                    && known.generation == self.generation
            });
            if unchanged {
                continue;
            }
            let wine = is_wine(process);
            let path = if wine {
                wine_executable(process.cmd())
            } else {
                process.exe().map(|p| p.to_string_lossy().into_owned())
            };
            due.push((*pid, started, fingerprint, wine, path));
        }
        // One read of the catalogue for all the names it has rules for.
        let windows = cfg!(target_os = "windows");
        self.catalog
            .prepare(due.iter().filter_map(|(_, _, _, wine, path)| {
                path.as_deref()
                    .filter(|path| !ignored(path))
                    .map(|path| (path, *wine || windows))
            }));
        for (pid, started, fingerprint, wine, path) in due {
            let Some(process) = self.system.process(pid) else {
                continue;
            };
            let game = path.as_deref().and_then(|path| {
                custom_match(&self.executables, path, wine || windows).or_else(|| {
                    if ignored(path) {
                        return None;
                    }
                    self.catalog
                        .matches(path, process.cmd(), wine || windows)
                        .or_else(|| self.steam.matches(path))
                        .or_else(|| {
                            let cwd = process.cwd().filter(|_| wine)?;
                            self.steam.matches(&cwd.to_string_lossy())
                        })
                        .or_else(|| {
                            self.builtin_fallbacks
                                .then(|| minecraft_match(path, process.cmd()))
                                .flatten()
                        })
                        .or_else(|| {
                            self.builtin_fallbacks
                                .then(|| known_game_fallback(path))
                                .flatten()
                        })
                })
            });
            if let (Some(exe), Some(matched)) = (path.as_deref(), game.as_ref()) {
                record_detected_exe(exe, &matched.name);
            }
            self.known.insert(
                pid.as_u32(),
                Known {
                    started,
                    fingerprint,
                    game,
                    exe_path: path.map(String::into_boxed_str),
                    generation: self.generation,
                },
            );
        }
        let mut overlay_candidates: Vec<(u64, ActiveOverlayGame)> = self
            .known
            .iter()
            .filter_map(|(&pid, known)| {
                let game = known.game.as_ref()?;
                if is_overlay_blacklisted(known.exe_path.as_deref(), &game.name) {
                    return None;
                }
                Some((
                    known.started,
                    ActiveOverlayGame {
                        pid,
                        name: game.name.clone(),
                        exe_path: known.exe_path.clone(),
                    },
                ))
            })
            .collect();
        overlay_candidates.sort_by_key(|(started, game)| (Reverse(*started), game.pid));
        let next_overlay: Vec<ActiveOverlayGame> = overlay_candidates
            .into_iter()
            .map(|(_, game)| game)
            .collect();
        if !next_overlay.is_empty() {
            self.overlay_games = next_overlay;
            self.overlay_misses = 0;
        } else if !self.overlay_games.is_empty() {
            self.overlay_misses += 1;
            if self.overlay_misses >= 2 {
                self.overlay_games.clear();
                self.overlay_misses = 0;
            }
        }
        self.selection.update(
            self.known.iter().filter_map(|(&pid, known)| {
                known
                    .game
                    .as_ref()
                    .filter(|game| {
                        !crate::activity::browser_media_source(&game.name)
                            && !custom_games::is_disabled(&self.disabled, &game.name)
                    })
                    .map(|game| Found {
                        identity: Identity {
                            pid,
                            started: known.started,
                        },
                        game: game.clone(),
                    })
            }),
            now_ms,
        )
    }
}

/// A standalone diagnostic used to measure real scans, without a Discord
/// connection, CPU sampling, background sleeps or printing the process list.
#[derive(Serialize)]
pub struct Measurement {
    pub rules: usize,
    pub processes: usize,
    pub samples: usize,
    pub cold_scan_ms: f64,
    pub warm_mean_ms: f64,
    pub warm_p95_ms: f64,
    /// The heap in use before the catalogue loads and after the scans, as
    /// glibc counts it.
    pub heap_before_kib: Option<u64>,
    pub heap_after_kib: Option<u64>,
}

fn heap_kib() -> Option<u64> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo2 only reads the allocator's counters.
        let info = unsafe { libc::mallinfo2() };
        Some(((info.uordblks + info.hblkhd) / 1024) as u64)
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        None
    }
}

pub fn measure(path: &Path, samples: usize) -> Result<Measurement> {
    anyhow::ensure!(
        (1..=1000).contains(&samples),
        "samples must be between 1 and 1000"
    );
    let heap_before_kib = heap_kib();
    let catalog = Catalog::read(path)?;
    let rules = catalog.rule_count();
    let mut detector = Detector::new(catalog, steam::roots());
    let started = Instant::now();
    detector.scan(crate::service::now_ms());
    let cold_scan_ms = started.elapsed().as_secs_f64() * 1000.;
    let mut timings = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        detector.scan(crate::service::now_ms());
        timings.push(started.elapsed().as_secs_f64() * 1000.);
    }
    timings.sort_by(f64::total_cmp);
    Ok(Measurement {
        rules,
        processes: detector.seen,
        samples,
        cold_scan_ms,
        warm_mean_ms: timings.iter().sum::<f64>() / samples as f64,
        warm_p95_ms: timings[(samples * 95 / 100).min(samples - 1)],
        heap_before_kib,
        heap_after_kib: heap_kib(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_executables_match_names_or_exact_paths() {
        let title = Arc::new(GameInfo {
            id: None,
            name: "Custom".into(),
        });
        let names = vec![("Game.exe".into(), title.clone())];
        assert!(custom_match(&names, "C:\\Games\\GAME.EXE", true).is_some());
        assert!(custom_match(&names, "/games/game.exe", false).is_none());
        assert!(custom_match(&names, "/games/OtherGame.exe", true).is_none());
        let paths = vec![("C:\\Games\\Game.exe".into(), title.clone())];
        assert!(custom_match(&paths, "\\\\?\\C:\\Games\\GAME.exe", true).is_some());
        assert!(custom_match(&paths, "C:\\Other\\Game.exe", true).is_none());
        let unc = vec![("\\\\server\\games\\game.exe".into(), title.clone())];
        assert!(custom_match(&unc, "\\\\?\\UNC\\SERVER\\games\\GAME.exe", true).is_some());
        let unix = vec![("/games/game".into(), title)];
        assert!(custom_match(&unix, "/games/game", false).is_some());
        assert!(custom_match(&unix, "/other/games/game", false).is_none());
    }

    fn found(pid: u32, started: u64, name: &str) -> Found {
        Found {
            identity: Identity { pid, started },
            game: Arc::new(GameInfo {
                id: Some(42),
                name: name.into(),
            }),
        }
    }

    #[test]
    fn detection_is_stable_tolerates_one_miss_and_distinguishes_reused_pids() {
        let mut state = Selection::default();
        let first = state.update(vec![found(10, 100, "Game")], 300_000).unwrap();
        assert_eq!(first["timestamps"]["start"], 100_000);
        let unchanged = state
            .update(
                vec![found(10, 100, "Game"), found(20, 200, "Other")],
                300_000,
            )
            .unwrap();
        assert!(
            Arc::ptr_eq(&first, &unchanged),
            "no new JSON while the game is unchanged"
        );
        assert_eq!(state.update(vec![], 300_000), Some(first.clone()));
        assert_eq!(
            state.update(vec![found(10, 100, "Game")], 300_000),
            Some(first.clone())
        );
        assert_eq!(
            state.update(vec![found(10, 200, "Game")], 300_000),
            Some(first)
        );
        let restarted = state.update(vec![found(10, 200, "Game")], 300_000).unwrap();
        assert_eq!(restarted["timestamps"]["start"], 200_000);
        assert!(state.update(vec![], 300_000).is_some());
        assert!(state.update(vec![], 300_000).is_none());
    }

    #[test]
    fn ignores_runtime_helpers_launchers_and_anti_cheat() {
        for path in [
            "/usr/bin/wine64",
            "C:\\Windows\\explorer.exe",
            "/games/game/EasyAntiCheat_EOS.exe",
            "/games/game/UnityCrashHandler64.exe",
        ] {
            assert!(ignored(path), "{path}");
        }
        assert!(!ignored("/games/Game/game.exe"));
        assert!(
            !ignored("/games/Factorio/bin/x64/factorio"),
            "real native game must not be ignored"
        );
    }

    #[test]
    fn overlay_blacklist_rejects_wallpaper_engine_browsers_utilities_and_system_processes() {
        let blocked = [
            // Wallpaper Engine binaries & folder
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper32.exe",
                ),
                "Wallpaper Engine",
            ),
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
                ),
                "Wallpaper Engine",
            ),
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\bin\webwallpaper32.exe",
                ),
                "Wallpaper Engine",
            ),
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\bin\ui32.exe",
                ),
                "UI",
            ),
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\launcher.exe",
                ),
                "Launcher",
            ),
            (None, "Wallpaper Engine"),
            // Browsers
            (
                Some(r"C:\Program Files\Mozilla Firefox\firefox.exe"),
                "Firefox",
            ),
            (
                Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                "Google Chrome",
            ),
            (
                Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                "Microsoft Edge",
            ),
            // Capture / screen utilities
            (
                Some(r"C:\Program Files\obs-studio\bin\64bit\obs64.exe"),
                "OBS Studio",
            ),
            (Some(r"C:\Program Files\ShareX\ShareX.exe"), "ShareX"),
            // Discord / Yapfast / chat
            (
                Some(r"C:\Users\user\AppData\Local\Discord\app-1.0\Discord.exe"),
                "Discord",
            ),
            (Some(r"C:\Dev\yapfast\yapfast.exe"), "Yapfast"),
            // Windows system processes
            (Some(r"C:\Windows\explorer.exe"), "Explorer"),
            (Some(r"C:\Windows\System32\svchost.exe"), "Service Host"),
            (Some(r"C:\Windows\System32\Taskmgr.exe"), "Task Manager"),
            (Some(r"C:\Windows\System32\dwm.exe"), "DWM"),
            // Standalone launcher GUIs (not games)
            (
                Some(r"C:\Program Files\PrismLauncher\prismlauncher.exe"),
                "Prism Launcher",
            ),
            (Some(r"C:\Program Files (x86)\Steam\steam.exe"), "Steam"),
        ];
        for (path, name) in blocked {
            assert!(
                is_overlay_blacklisted(path, name),
                "expected blacklisted: path={path:?}, name={name}"
            );
        }

        let allowed = [
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\dota 2 beta\game\bin\win64\dota2.exe",
                ),
                "Dota 2",
            ),
            (
                Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\Counter-Strike Global Offensive\game\bin\win64\cs2.exe",
                ),
                "Counter-Strike 2",
            ),
            (
                Some(
                    r"C:\Program Files\WindowsApps\Microsoft.MinecraftUWP_1.21\Minecraft.Windows.exe",
                ),
                "Minecraft",
            ),
            (
                Some(r"C:\Users\whyfo\AppData\Roaming\PrismLauncher\java\bin\javaw.exe"),
                "Minecraft",
            ),
            (
                Some(r"C:\Users\whyfo\AppData\Roaming\.tlauncher\jvms\jre\bin\javaw.exe"),
                "Minecraft",
            ),
            (
                Some(r"C:\Games\CustomIndie\my_game.exe"),
                "Custom Indie Game",
            ),
        ];
        for (path, name) in allowed {
            assert!(
                !is_overlay_blacklisted(path, name),
                "real game must NOT be blacklisted: path={path:?}, name={name}"
            );
        }
    }

    #[test]
    fn minecraft_java_recognized_across_launchers_and_rejects_non_game_jvms() {
        let to_args = |items: &[&str]| {
            items
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };

        // Official Minecraft Launcher
        assert_eq!(
            minecraft_match(
                r"C:\Program Files (x86)\Minecraft Launcher\runtime\java-runtime-delta\bin\javaw.exe",
                &to_args(&[
                    "javaw.exe",
                    "-Xmx4G",
                    "net.minecraft.client.main.Main",
                    "--version",
                    "1.21.4",
                    "--gameDir",
                    r"C:\Users\whyfo\AppData\Roaming\.minecraft",
                    "--assetIndex",
                    "19",
                ]),
            )
            .as_deref()
            .map(|g| g.name.as_ref()),
            Some("Minecraft")
        );

        // Prism Launcher
        assert!(
            minecraft_match(
                r"C:\Users\whyfo\AppData\Roaming\PrismLauncher\java\bin\javaw.exe",
                &to_args(&[
                    "javaw.exe",
                    "-cp",
                    "NewLaunch.jar",
                    "org.prismlauncher.EntryPoint",
                ]),
            )
            .is_some()
        );

        // MultiMC
        assert!(
            minecraft_match(
                r"C:\Games\MultiMC\java\bin\javaw.exe",
                &to_args(&["javaw.exe", "org.multimc.EntryPoint"]),
            )
            .is_some()
        );

        // Modrinth (Fabric)
        assert!(
            minecraft_match(
                r"C:\Users\whyfo\AppData\Roaming\ModrinthApp\meta\java_versions\zulu21\bin\javaw.exe",
                &to_args(&[
                    "javaw.exe",
                    "net.fabricmc.loader.impl.launch.knot.KnotClient",
                    "--gameDir",
                    r"C:\Users\whyfo\AppData\Roaming\ModrinthApp\profiles\SMP",
                ]),
            )
            .is_some()
        );

        // CurseForge (Forge / BootstrapLauncher)
        assert!(
            minecraft_match(
                r"C:\Users\whyfo\curseforge\minecraft\Install\runtime\bin\javaw.exe",
                &to_args(&[
                    "javaw.exe",
                    "cpw.mods.bootstraplauncher.BootstrapLauncher",
                    "--launchTarget",
                    "forgeclient",
                ]),
            )
            .is_some()
        );

        // TLauncher launched game (must match!)
        assert!(
            minecraft_match(
                r"C:\Users\whyfo\AppData\Roaming\.tlauncher\jvms\jre\bin\javaw.exe",
                &to_args(&[
                    "javaw.exe",
                    "net.minecraft.client.main.Main",
                    "--gameDir",
                    r"C:\Users\whyfo\AppData\Roaming\.minecraft",
                    "--assetIndex",
                    "17",
                ]),
            )
            .is_some()
        );

        // TLauncher's own launcher GUI JVM (must NOT match as a running game!)
        assert!(
            minecraft_match(
                r"C:\Users\whyfo\AppData\Roaming\.tlauncher\jvms\jre\bin\javaw.exe",
                &to_args(&["javaw.exe", "org.tlauncher.tlauncher.rmo.TLauncher"]),
            )
            .is_none()
        );

        // Unrelated Java tool (Gradle / IDE) must NOT match
        assert!(
            minecraft_match(
                r"C:\Program Files\Java\jdk-21\bin\java.exe",
                &to_args(&["java.exe", "-jar", "gradle-wrapper.jar", "build"]),
            )
            .is_none()
        );

        // Bedrock UWP
        assert!(
            minecraft_match(
                r"C:\Program Files\WindowsApps\Microsoft.MinecraftUWP_1.21\Minecraft.Windows.exe",
                &[],
            )
            .is_some()
        );
    }

    #[test]
    fn wine_uses_the_game_executable_and_preserves_spaces() {
        let args = [
            "/usr/bin/wine64",
            "--debug=helper.exe",
            "\"C:\\Program Files\\Game\\Game.EXE\"",
            "--fullscreen",
        ]
        .map(std::ffi::OsString::from);
        assert_eq!(
            wine_executable(&args).as_deref(),
            Some("C:\\Program Files\\Game\\Game.EXE")
        );
        assert!(wine_executable(&[std::ffi::OsString::from("/usr/bin/wineserver")]).is_none());
    }

    #[test]
    fn fixture_process() {
        if std::env::var_os("YAPFAST_TEST_GAME_FIXTURE").is_none() {
            return;
        }
        use std::io::Read;
        let _ = std::io::stdin().read_exact(&mut [0_u8]);
    }

    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn custom(executable: &str, name: &str) -> custom_games::CustomGame {
        custom_games::CustomGame {
            executable: executable.into(),
            name: name.into(),
        }
    }

    #[test]
    fn scans_an_actual_game_process() {
        // Hard-link the test binary so no shell, external game or duplicate
        // large executable is needed. The fixture waits on its stdin pipe.
        let executable = std::env::current_exe().unwrap();
        let directory = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
        let name = if cfg!(target_os = "windows") {
            "yapfast_fixture_game.exe"
        } else {
            "yapfast_fixture_game"
        };
        let game = directory.path().join(name);
        std::fs::hard_link(&executable, &game).unwrap();
        let mut child = Child(
            std::process::Command::new(&game)
                .args(["--exact", "game_detection::tests::fixture_process"])
                .env("YAPFAST_TEST_GAME_FIXTURE", "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let rules = directory.path().join("rules.json");
        std::fs::write(
            &rules,
            serde_json::to_vec(&json!([{"id":"42", "name":"Native Fixture",
            "executables":[{"os":catalog::host_os(),"name":name,"arguments":"--exact"}]}]))
            .unwrap(),
        )
        .unwrap();
        let mut detector =
            Detector::new(Catalog::default(), Vec::new()).without_builtin_fallbacks();
        assert!(detector.scan(crate::service::now_ms()).is_none());
        // A weekly catalogue update can add argument-dependent rules for a
        // process that was already cached before its game became recognizable.
        detector.replace_catalog(Catalog::read(&rules).unwrap());
        let shown = detector.scan(crate::service::now_ms()).unwrap();
        assert_eq!(shown["name"], "Native Fixture");
        assert_eq!(shown["application_id"], "42");
        assert_eq!(detector.overlay_games().len(), 1);
        assert_eq!(&*detector.overlay_games()[0].name, "Native Fixture");
        assert_eq!(detector.overlay_games()[0].pid, child.0.id());
        // Disabling a real game in Discord Activity rules hides it from Discord
        // Rich Presence status, while keeping it eligible for the in-game voice overlay.
        detector.set_disabled(&["native fixture".into()]);
        assert!(detector.scan(crate::service::now_ms()).is_none());
        assert_eq!(detector.overlay_games().len(), 1);
        assert_eq!(&*detector.overlay_games()[0].name, "Native Fixture");
        assert_eq!(detector.overlay_games()[0].pid, child.0.id());
        detector.set_disabled(&[]);
        assert_eq!(
            detector.scan(crate::service::now_ms()).unwrap()["name"],
            "Native Fixture"
        );
        detector.set_executables(&[custom(name, "My custom title")]);
        let shown = detector.scan(crate::service::now_ms()).unwrap();
        assert_eq!(shown["name"], "My custom title");
        assert!(shown.get("application_id").is_none());
        detector.set_executables(&[custom(&game.to_string_lossy(), "Renamed live")]);
        assert_eq!(
            detector.scan(crate::service::now_ms()).unwrap()["name"],
            "Renamed live"
        );
        detector.set_executables(&[]);
        assert_eq!(
            detector.scan(crate::service::now_ms()).unwrap()["name"],
            "Native Fixture"
        );
        assert!(!detector.check_active_exit(), "a running game stays shown");
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(
            !detector.check_active_exit(),
            "one missing sample is tolerated"
        );
        assert!(
            detector.check_active_exit(),
            "two checks confirm the game exited"
        );
        assert!(detector.overlay_games().is_empty());
        assert!(detector.scan(crate::service::now_ms()).is_none());
        assert!(!detector.check_active_exit(), "nothing to check after exit");
    }

    #[test]
    fn disabled_discord_activity_rule_keeps_dota2_in_overlay_and_known_fallback_matches() {
        for (path, expected) in [
            (
                r"C:\Program Files (x86)\Steam\steamapps\common\dota 2 beta\game\bin\win64\dota2.exe",
                Some("Dota 2"),
            ),
            (
                r"D:\SteamLibrary\steamapps\common\Counter-Strike Global Offensive\game\bin\win64\cs2.exe",
                Some("Counter-Strike 2"),
            ),
            (r"C:\Games\Subnautica\Subnautica.exe", Some("Subnautica")),
            (
                r"C:\Users\whyfo\AppData\Local\Roblox\Versions\version-abc\RobloxPlayerBeta.exe",
                Some("Roblox"),
            ),
            (
                r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe",
                Some("Fortnite"),
            ),
            (r"C:\Program Files\Mozilla Firefox\firefox.exe", None),
            (
                r"C:\Program Files (x86)\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe",
                None,
            ),
            (r"C:\Program Files (x86)\Steam\steam.exe", None),
        ] {
            let got = known_game_fallback(path).map(|g| g.name.to_string());
            assert_eq!(got.as_deref(), expected, "path={path}");
        }

        // Simulate a running Dota 2 process with "dota 2" disabled in Discord Activity rules:
        // Discord status (`selection`) must stay None, while `overlay_games` MUST include Dota 2.
        let mut detector = Detector::new(Catalog::default(), Vec::new());
        detector.set_disabled(&["dota 2".into(), "dota2.exe".into()]);
        detector.known.insert(
            7777,
            Known {
                started: 1234,
                fingerprint: 1,
                game: known_game_fallback(
                    r"C:\Program Files (x86)\Steam\steamapps\common\dota 2 beta\game\bin\win64\dota2.exe",
                ),
                exe_path: Some(
                    r"C:\Program Files (x86)\Steam\steamapps\common\dota 2 beta\game\bin\win64\dota2.exe"
                        .into(),
                ),
                generation: detector.generation,
            },
        );
        // Verify overlay candidate filtering directly without killing live process list.
        let mut overlay_candidates: Vec<ActiveOverlayGame> = detector
            .known
            .iter()
            .filter_map(|(&pid, known)| {
                let game = known.game.as_ref()?;
                if is_overlay_blacklisted(known.exe_path.as_deref(), &game.name) {
                    return None;
                }
                Some(ActiveOverlayGame {
                    pid,
                    name: game.name.clone(),
                    exe_path: known.exe_path.clone(),
                })
            })
            .collect();
        assert_eq!(overlay_candidates.len(), 1);
        assert_eq!(&*overlay_candidates[0].name, "Dota 2");
        assert_eq!(overlay_candidates[0].pid, 7777);
        detector.overlay_games = std::mem::take(&mut overlay_candidates);
        // Calling `set_disabled` again must NOT evict Dota 2 from `overlay_games`.
        detector.set_disabled(&["dota 2".into(), "minecraft".into()]);
        assert_eq!(detector.overlay_games().len(), 1);
        assert_eq!(&*detector.overlay_games()[0].name, "Dota 2");
        // Discord status selection still respects `disabled`.
        let status = detector.selection.update(
            detector.known.iter().filter_map(|(&pid, known)| {
                known
                    .game
                    .as_ref()
                    .filter(|game| !custom_games::is_disabled(&detector.disabled, &game.name))
                    .map(|game| Found {
                        identity: Identity {
                            pid,
                            started: known.started,
                        },
                        game: game.clone(),
                    })
            }),
            2_000_000,
        );
        assert!(status.is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn recognizes_a_launcher_execing_a_game_without_changing_pid() {
        use std::io::Write;
        let executable = std::env::current_exe().unwrap();
        let directory = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
        let game = directory.path().join("yf_exec_game");
        std::fs::hard_link(&executable, &game).unwrap();
        let mut child = Child(
            // exec from a single-threaded shell, as real launch scripts do.
            // proot crashes when libtest's worker thread execs a new image.
            std::process::Command::new("sh")
                .args([
                    "-c",
                    "read -r ready; exec \"$1\" --exact game_detection::tests::fixture_process",
                    "yapfast-test-launcher",
                ])
                .arg(&game)
                .env("YAPFAST_TEST_GAME_FIXTURE", "1")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let rules = directory.path().join("rules.json");
        std::fs::write(
            &rules,
            r#"[{"name":"Exec Game","executables":[{"os":"linux","name":"yf_exec_game"}]}]"#,
        )
        .unwrap();
        let mut detector = Detector::new(Catalog::read(&rules).unwrap(), Vec::new());
        assert!(detector.scan(crate::service::now_ms()).is_none());
        child
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"ready\n")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(activity) = detector.scan(crate::service::now_ms()) {
                assert_eq!(activity["name"], "Exec Game");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not refresh after exec(): child={:?}, kernel_exe={:?}, cmdline={:?}",
                child.0.try_wait(),
                std::fs::read_link(format!("/proc/{}/exe", child.0.id())),
                std::fs::read(format!("/proc/{}/cmdline", child.0.id()))
                    .map(|s| String::from_utf8_lossy(&s).into_owned())
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
