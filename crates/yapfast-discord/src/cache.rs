//! Discord as Yapfast last saw it, on disk, so the next start shows it at once
//! while Yapfast connects, and Discord's answers replace it as they come.
//!
//! - `discord-account.json`: who the account is, its servers and their
//!   channels, its DMs, friends and status; the names Yapfast learned, which
//!   messages and member lists show people by; and the member lists shown
//!   lately. Calls and who is in voice are left out, since they're over by
//!   then. Written at most every [`SAVE_DELAY`] while connected.
//! - `discord-messages/`: each channel shown lately, its newest
//!   [`CHANNEL_MESSAGES`] messages, for the [`CHANNELS`] used last.
//! - `discord-profiles/`: each profile shown lately, outside servers or in
//!   one, as Discord last gave it, for the [`PROFILES`] shown last. A card
//!   shows it at once while Discord's answer comes.
//! - `discord-pictures/`: avatars, banners, server icons, emoji and
//!   stickers. Discord gives each version of a picture its own address, so
//!   a kept one never goes stale. The least lately shown go past
//!   [`PICTURES_SIZE`].
//! - `discord-previews/`: the media proxy's previews of attachments and
//!   links. The least lately shown go past [`PREVIEWS_SIZE`].
//! - `discord-videos/`: the video playing, while it does; see [`videos`].
//! - `discord-build-number`: the web client's build number as its page last
//!   gave it, so a start connects with it at once; see
//!   [`crate::api::Api::learn_build_number`].
//! - `discord-favorite-gifs.json`: the favourite GIFs, as Discord's settings
//!   last gave them, so the picker shows them before Discord answers.
//! - `discord-gifs/`: a thumbnail of each favourite GIF, by its picture's
//!   address, for as long as the GIF is favourited: see
//!   [`retain_gif_thumbnails`]. The least lately shown go past [`GIFS_SIZE`].
//! - `discord-gif-home/`: the home's pictures, each trending term's first GIF,
//!   fetched ahead so the home shows at once; see [`retain_gif_home`].
//! - `discord-gif-home.json`: the home as Discord last answered it, with when,
//!   so a start within [`GIF_HOME_FRESH`] shows it without asking Discord. It
//!   is public — nobody's data — so it is not sealed.
//! - `discord-server-stickers.json`: each server's own stickers, by its id, as
//!   the picker last had them, so it lists them at once next time.
//! - `discord-sticker-packs.json`: Discord's default sticker packs, as the
//!   picker last had them and when, so it shows them at once and fetches
//!   their pictures ahead of opening. Public — every account has the same
//!   ones — so it is not sealed.
//!
//! The files name the login they belong to by a hash of the token, so another
//! account linked meanwhile starts empty, and unlinking deletes them all.
//! They're readable only by the user. The account, messages, profiles,
//! favourite GIFs and previews are encrypted, with a key kept beside the
//! token in the OS credential store (see [`sealed`]), so a backup or a disk
//! read without it shows none of them. The pictures, public on Discord's
//! CDN, aren't, nor the video playing, gone once it stops.

mod sealed;

use std::{
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::{
    member_list::MemberList,
    message::{Message, Names, SavedNames},
    profile::Profile,
    service::{Snapshot, Status},
};

/// Changes within this long go to disk together.
const SAVE_DELAY: Duration = Duration::from_secs(180);
/// Minimum interval between background runtime cache prunes.
const PRUNE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Where on Discord's CDN the pictures Yapfast keeps live.
const PICTURE_PATHS: [&str; 11] = [
    "/assets/",
    "/app-assets/",
    "/app-icons/",
    "/avatars/",
    "/banners/",
    "/embed/avatars/",
    "/guilds/",
    "/icons/",
    "/media/v1/collectibles-shop/",
    "/emojis/",
    "/stickers/",
];
/// The most the kept pictures take; the least lately shown go first.
const PICTURES_SIZE: u64 = 64 * 1024 * 1024;
/// The most the kept previews take; the least lately shown go first.
const PREVIEWS_SIZE: u64 = 192 * 1024 * 1024;
/// The most the favourite GIFs' thumbnails take; the least lately shown go
/// first. A start fetches ahead no further than [`prune`] brings them down to,
/// so it doesn't fetch again what pruning just let go.
const GIFS_SIZE: u64 = 200 * 1024 * 1024;
/// Downloads larger than this aren't kept, such as a file being saved.
const LARGEST_PICTURE: usize = 8 * 1024 * 1024;
/// The most channels whose messages are kept; the least lately used go.
const CHANNELS: usize = 300;
/// Of each channel, the newest messages kept.
pub const CHANNEL_MESSAGES: usize = 100;
/// The most profiles kept; the least lately shown go. One takes 1-5 KB.
const PROFILES: usize = 500;

pub(crate) use sealed::Key;
pub(crate) use sealed::{new_key, read_key, write_key};

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
/// Active account ID scoping account-specific cache files into
/// `discord-accounts/<id>/`. `None` uses the legacy root layout.
static ACCOUNT: Mutex<Option<String>> = Mutex::new(None);
/// The login whose files are read and written: a hash of its token.
static LOGIN: Mutex<Option<String>> = Mutex::new(None);
/// The key they're encrypted with, while the credential store gives one.
static KEY: Mutex<Option<Key>> = Mutex::new(None);
type CachedLists = (Option<Arc<[Arc<MemberList>]>>, u64);

/// The member lists to save with the account, as the service last kept them,
/// with a monotonic version so [`keep`] skips writes when nothing persistent changed.
static LISTS: Mutex<CachedLists> = Mutex::new((None, 0));
static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);
static PRUNING: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
struct Saved {
    snapshot: Arc<Snapshot>,
    #[serde(default)]
    names: SavedNames,
    #[serde(default)]
    lists: Vec<MemberList>,
}

/// [`Saved`] as it's written, from what the service holds rather than
/// copies of it.
#[derive(Serialize)]
struct Saving<'a> {
    snapshot: &'a Snapshot,
    names: LockedNames<'a>,
    lists: &'a [&'a MemberList],
}

/// The names, read only while they're written, so learning names waits
/// for them alone rather than the whole account.
struct LockedNames<'a>(&'a RwLock<Names>);

impl Serialize for LockedNames<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let names = self
            .0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        names.saving().serialize(serializer)
    }
}

/// What the account file held for this login.
#[derive(Default)]
pub(crate) struct Loaded {
    pub snapshot: Snapshot,
    pub names: Names,
    pub lists: Vec<MemberList>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// Cache and token tests both change the process-wide cache path and account.
#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Keeps the account in `file` from now on, and the rest beside it.
pub fn keep_in(file: PathBuf) {
    *lock(&FILE) = Some(file);
    prune_current_dirs();
}

/// Scopes account-specific cache files (`discord-account.json`, messages,
/// profiles, previews, favorite GIFs, videos) to `user_id` under
/// `<root>/discord-accounts/<user_id>/`. `None` selects the legacy root path.
pub fn set_account(user_id: Option<&str>) {
    let clean = user_id.and_then(valid_account_id).map(str::to_owned);
    let changed = {
        let mut slot = lock(&ACCOUNT);
        if *slot == clean {
            false
        } else {
            *slot = clean;
            true
        }
    };
    if changed {
        let mut lists = lock(&LISTS);
        lists.0 = None;
        lists.1 = lists.1.wrapping_add(1);
    }
}

fn valid_account_id(id: &str) -> Option<&str> {
    let id = id.trim();
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

fn account_dir_for(root_file: &Path, user_id: &str) -> Option<PathBuf> {
    let uid = valid_account_id(user_id)?;
    Some(root_file.parent()?.join("discord-accounts").join(uid))
}

fn prune_current_dirs() {
    *lock(&LAST_PRUNE) = Some(Instant::now());
    if let (Some(pictures), Some(gifs), Some(messages), Some(profiles), Some(videos)) = (
        pictures(),
        gifs(),
        messages_directory(),
        profiles_directory(),
        videos(),
    ) {
        let text = [self::file(), favorite_gifs_file()];
        let previews = previews();
        let gif_home = gif_home();
        // Pictures kept before the previews were apart, and encrypted,
        // have them among them: they go, out of the way first.
        let earlier = pictures.with_extension("earlier");
        if let Some(previews) = &previews
            && !previews.exists()
        {
            let _ = std::fs::rename(&pictures, &earlier);
            let _ = std::fs::create_dir_all(previews);
        }
        std::thread::spawn(move || {
            let _ = std::fs::remove_dir_all(&earlier);
            unsealed(text.into_iter().flatten(), [&messages, &profiles]);
            if let Some(previews) = &previews {
                prune(previews, PREVIEWS_SIZE, usize::MAX);
            }
            prune(&pictures, PICTURES_SIZE, usize::MAX);
            // Downloads Yapfast didn't finish before it last closed.
            for_each_file(&gifs, |file| {
                if is_gif_download(file) {
                    let _ = std::fs::remove_file(file);
                }
            });
            prune(&gifs, GIFS_SIZE, usize::MAX);
            if let Some(gif_home) = &gif_home {
                for_each_file(gif_home, |file| {
                    if is_gif_download(file) {
                        let _ = std::fs::remove_file(file);
                    }
                });
                prune(gif_home, GIFS_SIZE, usize::MAX);
            }
            prune(&messages, u64::MAX, CHANNELS);
            prune(&profiles, u64::MAX, PROFILES);
            // Videos played before Yapfast last closed.
            prune(&videos, 0, 0);
        });
    }
}

/// Runs a debounced background prune of bounded disk caches during long
/// sessions, leaving in-progress downloads, partial writes and active videos untouched.
fn maybe_prune_runtime() {
    let now = Instant::now();
    {
        let mut last = lock(&LAST_PRUNE);
        if last.is_some_and(|prev| now.duration_since(prev) < PRUNE_INTERVAL) {
            return;
        }
        if PRUNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        *last = Some(now);
    }
    let Some((pictures, gifs, messages, profiles)) = (|| {
        Some((
            pictures()?,
            gifs()?,
            messages_directory()?,
            profiles_directory()?,
        ))
    })() else {
        PRUNING.store(false, Ordering::Release);
        return;
    };
    let previews = previews();
    let gif_home = gif_home();
    if std::thread::Builder::new()
        .name("yapfast-cache-prune".into())
        .spawn(move || {
            struct Guard;
            impl Drop for Guard {
                fn drop(&mut self) {
                    PRUNING.store(false, Ordering::Release);
                }
            }
            let _guard = Guard;
            if let Some(previews) = &previews {
                prune(previews, PREVIEWS_SIZE, usize::MAX);
            }
            prune(&pictures, PICTURES_SIZE, usize::MAX);
            prune(&gifs, GIFS_SIZE, usize::MAX);
            if let Some(gif_home) = &gif_home {
                prune(gif_home, GIFS_SIZE, usize::MAX);
            }
            prune(&messages, u64::MAX, CHANNELS);
            prune(&profiles, u64::MAX, PROFILES);
        })
        .is_err()
    {
        PRUNING.store(false, Ordering::Release);
    }
}

/// Deletes `files`, and those in `directories`, that Yapfast kept before it
/// encrypted them.
fn unsealed(files: impl Iterator<Item = PathBuf>, directories: [&Path; 2]) {
    let kept = directories
        .into_iter()
        .filter_map(|directory| std::fs::read_dir(directory).ok())
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        // Not one being written, which ends in `.partial`.
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "json")
        });
    for file in files.chain(kept) {
        if file.is_file() && !sealed::is_sealed(&file) {
            let _ = std::fs::remove_file(&file);
        }
    }
}

fn root_file() -> Option<PathBuf> {
    lock(&FILE).clone()
}

fn file() -> Option<PathBuf> {
    let root = root_file()?;
    let account = lock(&ACCOUNT).clone();
    match account
        .as_deref()
        .and_then(|uid| account_dir_for(&root, uid))
    {
        Some(dir) => Some(dir.join("discord-account.json")),
        None => Some(root),
    }
}

/// Public, account-independent game catalogue, stored beside the account cache.
pub(crate) fn games_file() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-games.json"))
}

/// Public, account-independent cache of resolved Discord RPC `mp:external/...`
/// cover proxy keys so familiar tracks skip `/external-assets` after restarts.
pub(crate) fn rpc_assets_file() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-rpc-assets.json"))
}

/// The web client's build number as its page last gave it, public and the
/// same for every account, kept beside the account cache. It reads the
/// disk, so the async side calls it off its threads.
pub(crate) fn build_number() -> Option<u64> {
    std::fs::read_to_string(build_number_file()?)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|&number| number > 0)
}

/// Keeps the build number for [`build_number`].
pub(crate) fn keep_build_number(number: u64) {
    let Some(file) = build_number_file() else {
        return;
    };
    if let Err(error) = write_bytes(&file, format!("{number}\n").as_bytes()) {
        tracing::warn!(%error, "could not keep Discord's build number");
    }
}

fn build_number_file() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-build-number"))
}

fn pictures() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-pictures"))
}

fn previews() -> Option<PathBuf> {
    Some(file()?.with_file_name("discord-previews"))
}

fn favorite_gifs_file() -> Option<PathBuf> {
    Some(file()?.with_file_name("discord-favorite-gifs.json"))
}

/// The favourite GIFs kept for this login. It reads the disk, so the async
/// side calls it off its threads.
pub fn favorite_gifs() -> Option<Vec<crate::gifs::Favorite>> {
    // As Discord's settings carry them: see [`crate::gifs::write_favorites`].
    let settings: String = read_sealed(&favorite_gifs_file()?, "the saved favourite GIFs")?;
    crate::gifs::read_favorites(&settings)
}

/// How many pictures this login has kept, for telling a start that has never
/// shown one from one whose cache was filled before.
pub fn pictures_kept() -> usize {
    pictures().map(|folder| kept_in(&folder)).unwrap_or(0)
}

/// The files `folder` holds, which is none that isn't there.
fn kept_in(folder: &std::path::Path) -> usize {
    std::fs::read_dir(folder)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

/// Keeps the favourite GIFs for this login, as [`favorite_gifs`] reads them.
pub fn keep_favorite_gifs(favorites: &[crate::gifs::Favorite]) {
    let Some(file) = favorite_gifs_file() else {
        return;
    };
    if let Err(error) = write_sealed(&file, &crate::gifs::write_favorites(favorites)) {
        tracing::warn!(%error, "could not save the favourite GIFs");
    }
}

fn gifs() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-gifs"))
}

fn gif_home() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-gif-home"))
}

fn gif_home_answer_file() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-gif-home.json"))
}

/// How long the home Discord answered is shown before it is asked for again:
/// its terms are trending ones, which move daily.
pub const GIF_HOME_FRESH: u64 = 24 * 60 * 60 * 1000;

/// The GIF picker's home as Discord last answered it: its terms with their first
/// GIF, the Trending GIFs tile's GIF, and when the answer came.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptHome {
    /// When Discord's answer came, in Unix milliseconds.
    pub fetched: u64,
    pub terms: Vec<KeptTerm>,
    pub preview: Option<KeptHomeGif>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptTerm {
    pub name: String,
    pub src: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KeptHomeGif {
    pub id: Option<String>,
    pub url: String,
    pub src: String,
    pub gif_src: String,
    pub width: u32,
    pub height: u32,
}

/// The home Discord last answered, read from the disk.
pub fn gif_home_answer() -> Option<KeptHome> {
    read_home(&gif_home_answer_file()?)
}

/// [`gif_home_answer`] in the file given, which a test can give it.
fn read_home(file: &std::path::Path) -> Option<KeptHome> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// Keeps the home Discord just answered, stamped with the time, so a start
/// within [`GIF_HOME_FRESH`] shows it without asking again.
pub fn keep_gif_home_answer(home: &KeptHome) {
    let Some(file) = gif_home_answer_file() else {
        return;
    };
    write_home(&file, home);
}

/// [`keep_gif_home_answer`] into the file given, which a test can give it.
fn write_home(file: &std::path::Path, home: &KeptHome) {
    let Ok(text) = serde_json::to_vec(home) else {
        return;
    };
    if let Err(error) = write_bytes(file, &text) {
        tracing::warn!(%error, "could not keep the GIF picker's home");
    }
}

/// Whether an answer that came at `fetched` is still worth showing.
pub fn gif_home_is_fresh(fetched: u64) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default();
    now.saturating_sub(fetched) < GIF_HOME_FRESH
}

/// Where the thumbnail of the favourite GIF whose picture is at `url` is
/// kept, and where its picture downloads to first.
fn gif_file(url: &str) -> Option<PathBuf> {
    Some(gifs()?.join(hash(url)))
}

/// The thumbnail kept of the favourite GIF whose picture is at `url`.
pub fn kept_gif(url: &str) -> Option<PathBuf> {
    let file = gif_file(url).filter(|file| file.is_file())?;
    // Shown now, so pruning keeps it longer.
    touch(&file);
    Some(file)
}

/// Whether a thumbnail is kept of the favourite GIF whose picture is at `url`,
/// without counting as showing it.
pub fn has_gif(url: &str) -> bool {
    gif_file(url).is_some_and(|file| file.is_file())
}

/// Remembers that a start shouldn't ask for the favourite GIF at `url` again,
/// being too large to fetch ahead or gone: asking at every start would cost a
/// request each. A tile still asks when it shows.
pub fn skip_gif_ahead(url: &str) {
    if let Some(file) = gif_file(url) {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        let _ = open_in_folder(&options, &file.with_extension("skip"));
    }
}

/// Whether [`skip_gif_ahead`] remembers the favourite GIF at `url`.
pub fn gif_ahead_skipped(url: &str) -> bool {
    gif_file(url).is_some_and(|file| file.with_extension("skip").is_file())
}

/// How many more bytes a start may fetch ahead into `discord-gifs/`.
pub fn gif_room() -> u64 {
    let Some(directory) = gifs() else { return 0 };
    let mut used = 0;
    for_each_file(&directory, |file| {
        used += std::fs::metadata(file).map_or(0, |metadata| metadata.len());
    });
    (GIFS_SIZE / 4 * 3).saturating_sub(used)
}

/// Runs `each` on the files in `directory`.
fn for_each_file(directory: &Path, mut each: impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        each(&entry.path());
    }
}

fn is_gif_download(file: &Path) -> bool {
    file.extension()
        .is_some_and(|extension| extension == "download")
}

/// The home's picture kept for the GIF at `url`, which a tile reads.
pub fn kept_gif_home(url: &str) -> Option<PathBuf> {
    let file = gif_home()?.join(hash(url));
    file.is_file().then_some(file)
}

/// Keeps the home's picture at `url`, downloaded to `from`, as it came, for
/// its tile to animate from.
pub fn keep_gif_home(url: &str, from: &Path) -> Option<PathBuf> {
    let file = gif_home()?.join(hash(url));
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    match std::fs::rename(from, &file) {
        Ok(()) => {
            maybe_prune_runtime();
            Some(file)
        }
        Err(error) => {
            tracing::warn!(%error, "could not keep one of the home's GIFs");
            None
        }
    }
}

/// Keeps the home's pictures of exactly the GIFs at `urls`: the home is what it
/// shows now, so a picture it no longer offers goes.
pub fn retain_gif_home(urls: &[String]) {
    if let Some(directory) = gif_home() {
        retain_gifs_in(&directory, urls);
    }
}

/// Keeps thumbnails of no GIFs but the favourites at `urls`: one of a GIF
/// nobody favourites any more goes, whatever room is left.
pub fn retain_gif_thumbnails(urls: &[String]) {
    if let Some(directory) = gifs() {
        retain_gifs_in(&directory, urls);
    }
}

/// Deletes the pictures in `directory` of GIFs other than those at `urls`,
/// though not a download, which may be in progress.
fn retain_gifs_in(directory: &Path, urls: &[String]) {
    let keep: std::collections::HashSet<PathBuf> =
        urls.iter().map(|url| directory.join(hash(url))).collect();
    for_each_file(directory, |file| {
        if !keep.contains(&file.with_extension("")) && !is_gif_download(file) {
            let _ = std::fs::remove_file(file);
        }
    });
}

/// A new file to download the picture at `url` into, before it becomes the
/// favourite's thumbnail or makes one. It's this download's alone: two of one
/// GIF at once don't write over each other.
pub fn gif_download(url: &str) -> Option<(PathBuf, std::fs::File)> {
    static DOWNLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let number = DOWNLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = gif_file(url)?.with_extension(format!("{number}.download"));
    std::fs::create_dir_all(file.parent()?).ok()?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let opened = options.open(&file).ok()?;
    Some((file, opened))
}

/// Keeps `thumbnail` as the favourite's at `url`: a file to move there, as a
/// download from [`gif_download`] is, or bytes to write.
pub fn keep_gif(url: &str, thumbnail: KeptGif<'_>) -> Option<PathBuf> {
    let file = gif_file(url)?;
    let kept = match thumbnail {
        KeptGif::File(from) => std::fs::rename(from, &file).map_err(anyhow::Error::from),
        KeptGif::Bytes(data) => write_bytes(&file, data),
    };
    match kept {
        Ok(()) => {
            maybe_prune_runtime();
            Some(file)
        }
        Err(error) => {
            tracing::warn!(%error, "could not keep a favourite GIF's thumbnail");
            None
        }
    }
}

/// A favourite GIF's thumbnail to keep.
pub enum KeptGif<'a> {
    File(&'a Path),
    Bytes(&'a [u8]),
}

fn sticker_packs_file() -> Option<PathBuf> {
    Some(root_file()?.with_file_name("discord-sticker-packs.json"))
}

/// How long Discord's default sticker packs, as it last answered them, are
/// shown before it is asked again: they change when it ships new ones.
pub const STICKER_PACKS_FRESH: u64 = 24 * 60 * 60 * 1000;

/// Discord's default sticker packs as the picker last had them, with when
/// they came.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KeptStickerPacks {
    /// When Discord's answer came, in Unix milliseconds.
    pub fetched: u64,
    pub packs: Vec<crate::stickers::Collection>,
}

/// Discord's default sticker packs as the picker last had them. It reads the
/// disk, so the async side calls it off its threads.
pub fn sticker_packs() -> Option<KeptStickerPacks> {
    read_packs(&sticker_packs_file()?)
}

/// [`sticker_packs`] from `file`, which a test can give it.
fn read_packs(file: &Path) -> Option<KeptStickerPacks> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// Keeps Discord's default sticker packs as they just came, stamped with the
/// time, so a start shows them without asking.
pub fn keep_sticker_packs(packs: Vec<crate::stickers::Collection>) {
    let Some(file) = sticker_packs_file() else {
        return;
    };
    write_packs(&file, packs);
}

/// [`keep_sticker_packs`] into `file`, which a test can give it.
fn write_packs(file: &Path, packs: Vec<crate::stickers::Collection>) {
    let kept = KeptStickerPacks {
        fetched: now(),
        packs,
    };
    let Ok(text) = serde_json::to_vec(&kept) else {
        return;
    };
    if let Err(error) = write_bytes(file, &text) {
        tracing::warn!(%error, "could not keep Discord's default sticker packs");
    }
}

/// Whether the packs that came at `fetched` are still worth showing as they
/// are, without asking Discord again.
pub fn sticker_packs_are_fresh(fetched: u64) -> bool {
    now().saturating_sub(fetched) < STICKER_PACKS_FRESH
}

/// This moment, in Unix milliseconds.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

fn messages_directory() -> Option<PathBuf> {
    Some(file()?.with_file_name("discord-messages"))
}

fn profiles_directory() -> Option<PathBuf> {
    Some(file()?.with_file_name("discord-profiles"))
}

/// Where a video downloads while it plays, on disk rather than in memory,
/// as the temporary directory may be. The file goes when playing stops.
pub fn videos() -> Option<PathBuf> {
    Some(file()?.with_file_name("discord-videos"))
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn current_login() -> Option<String> {
    lock(&LOGIN).clone()
}

fn current_key() -> Option<Key> {
    *lock(&KEY)
}

/// What was saved for this login, to show while connecting. From now on
/// the files are this login's, encrypted with `key`; without one, nothing is
/// read or kept.
pub(crate) fn load(token: &str, key: Option<Key>) -> Loaded {
    *lock(&LOGIN) = Some(hash(token));
    *lock(&KEY) = key;
    let Some(saved) =
        file().and_then(|file| read_sealed::<Saved>(&file, "the saved Discord account"))
    else {
        return Loaded::default();
    };
    let mut snapshot = Arc::unwrap_or_clone(saved.snapshot);
    snapshot.status = Status::Connecting;
    for conversation in &mut snapshot.conversations {
        Arc::make_mut(conversation).call = false;
    }
    Loaded {
        snapshot,
        names: Names::restore(saved.names),
        lists: saved.lists,
    }
}

/// Discord refreshed the login to `token`: the files the one before kept
/// are this one's from now on. Only the login's hash at the start of each
/// is written, in place, since the new one is as long. It writes to disk,
/// so the async side calls it off its threads.
pub(crate) fn relogin(previous: &str, token: &str) {
    let login = hash(token);
    let earlier = {
        let mut current = lock(&LOGIN);
        if current.as_deref() != Some(hash(previous).as_str()) {
            return;
        }
        current
            .replace(login.clone())
            .expect("matched the previous login")
    };
    let kept = [messages_directory(), profiles_directory(), previews()]
        .into_iter()
        .flatten()
        .filter_map(|directory| std::fs::read_dir(directory).ok())
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()));
    for file in [file(), favorite_gifs_file()]
        .into_iter()
        .flatten()
        .chain(kept)
    {
        if let Err(error) = sealed::relabel(&file, &earlier, &login)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "could not keep a Discord file for the refreshed login");
        }
    }
}

/// What `file` holds for this login, as it reads: none when it's missing,
/// another login's, or doesn't read with this key.
fn read_sealed<T: DeserializeOwned>(file: &Path, what: &str) -> Option<T> {
    let opening = match open_sealed(file) {
        Ok(opening) => opening,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::PermissionDenied {
                tracing::warn!(%error, "could not read {what}");
            }
            return None;
        }
    };
    match serde_json::from_reader(opening) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(%error, "could not read {what}");
            None
        }
    }
}

/// Opens `file`, encrypted for this login. Another login's, or any without
/// a key, is denied.
fn open_sealed(file: &Path) -> std::io::Result<sealed::Opening<std::fs::File>> {
    let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let (key, login) = (current_key(), current_login());
    let (Some(key), Some(login)) = (key, login) else {
        return Err(denied());
    };
    let (owner, opening) = sealed::open(file, &key)?;
    if owner != login {
        return Err(denied());
    }
    Ok(opening)
}

/// Writes `value` to `file` for this login, encrypted, as it goes. Without
/// a key it isn't kept.
fn write_sealed(file: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    write_sealed_with(file, |sealing| Ok(serde_json::to_writer(sealing, value)?))
}

/// Writes what `fill` puts in the writer to `file` as [`write_sealed`] does.
fn write_sealed_with(
    file: &Path,
    fill: impl FnOnce(
        &mut sealed::Sealing<&mut std::io::BufWriter<std::fs::File>>,
    ) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let (Some(key), Some(login)) = (current_key(), current_login()) else {
        return Ok(());
    };
    write_with(file, |writer| {
        let mut sealing = sealed::seal(writer, &key, &login)?;
        fill(&mut sealing)?;
        sealing.finish()?;
        Ok(())
    })
}

/// The member lists to save with the account from now on.
pub(crate) fn keep_lists(lists: Vec<Arc<MemberList>>) {
    let mut state = lock(&LISTS);
    state.0 = if lists.is_empty() {
        None
    } else {
        Some(Arc::from(lists))
    };
    state.1 = state.1.wrapping_add(1);
}

fn current_lists() -> (Option<Arc<[Arc<MemberList>]>>, u64) {
    let state = lock(&LISTS);
    (state.0.clone(), state.1)
}

fn names_saved_version(names: &RwLock<Names>) -> u64 {
    names
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .saved_version()
}

fn dirty_version(
    snapshot: &Snapshot,
    names: &RwLock<Names>,
    lists_version: u64,
) -> (u64, u64, u64) {
    (
        snapshot.persistent_version,
        names_saved_version(names),
        lists_version,
    )
}

async fn flush_dirty(
    snapshot: Arc<Snapshot>,
    names: &Arc<RwLock<Names>>,
    last_saved: &mut Option<(u64, u64, u64)>,
) {
    if snapshot.status != Status::Online {
        return;
    }
    let (lists, lists_version) = current_lists();
    let version = dirty_version(&snapshot, names, lists_version);
    if *last_saved == Some(version) {
        return;
    }
    let Some(file) = file() else {
        return;
    };
    let names = names.clone();
    let written = tokio::task::spawn_blocking(move || {
        save(&file, &snapshot, &names, lists.as_deref().unwrap_or(&[]))
    })
    .await;
    match written {
        Ok(Ok(())) => *last_saved = Some(version),
        Ok(Err(error)) => tracing::warn!(%error, "could not save the Discord account"),
        Err(_) => {}
    }
}

/// Saves the account while connected, a while after persistent state changes,
/// until the service ends. Ephemeral updates such as voice state, playing
/// status, and presence alone do not schedule disk writes.
pub(crate) async fn keep(snapshots: watch::Receiver<Arc<Snapshot>>, names: Arc<RwLock<Names>>) {
    keep_with_delay(snapshots, names, SAVE_DELAY).await;
}

async fn keep_with_delay(
    mut snapshots: watch::Receiver<Arc<Snapshot>>,
    names: Arc<RwLock<Names>>,
    delay: Duration,
) {
    let mut last_saved: Option<(u64, u64, u64)> = None;
    loop {
        if snapshots.changed().await.is_err() {
            let snapshot = snapshots.borrow_and_update().clone();
            flush_dirty(snapshot, &names, &mut last_saved).await;
            break;
        }
        let snapshot = snapshots.borrow_and_update().clone();
        if snapshot.status != Status::Online {
            continue;
        }
        let (_, lists_version) = current_lists();
        if last_saved == Some(dirty_version(&snapshot, &names, lists_version)) {
            continue;
        }
        // Coalesce further changes for `delay`, waking early only on shutdown
        // so pending persistent changes still flush cleanly.
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        let mut ended = false;
        loop {
            tokio::select! {
                () = &mut sleep => break,
                changed = snapshots.changed() => {
                    if changed.is_err() {
                        ended = true;
                        break;
                    }
                }
            }
        }
        let snapshot = snapshots.borrow_and_update().clone();
        flush_dirty(snapshot, &names, &mut last_saved).await;
        if ended {
            break;
        }
    }
}

/// Where a channel's messages are kept. Channel ids are numbers, which keeps
/// the name a plain file name.
fn channel_file(channel: &str) -> Option<PathBuf> {
    if channel.is_empty() || !channel.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(messages_directory()?.join(format!("{channel}.json")))
}

/// The messages kept of a channel for this login, oldest first.
/// Any ephemeral or Message-Logger-retained deleted entries are stripped so
/// legacy caches cannot restore deleted content.
pub fn messages(channel: &str) -> Vec<Message> {
    messages_sanitized(channel).0
}

/// Like [`messages`], also reporting whether legacy deleted/ephemeral entries
/// were stripped on restore so callers can mark the channel dirty for safe rewrite.
pub fn messages_sanitized(channel: &str) -> (Vec<Message>, bool) {
    let Some(file) = channel_file(channel) else {
        return (Vec::new(), false);
    };
    let Some(raw): Option<Vec<Message>> = read_sealed(&file, "a saved Discord channel") else {
        return (Vec::new(), false);
    };
    // Used now, so pruning keeps it longer.
    touch(&file);
    let raw_len = raw.len();
    let kept: Vec<Message> = raw
        .into_iter()
        .filter(|message| !message.ephemeral && !message.deleted)
        .collect();
    let stripped = kept.len() != raw_len;
    (kept, stripped)
}

#[derive(Default)]
struct ChannelSaveGate {
    latest_seq: u64,
    write_lock: std::sync::Arc<Mutex<()>>,
}

fn save_gates() -> &'static Mutex<std::collections::HashMap<PathBuf, ChannelSaveGate>> {
    static GATES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, ChannelSaveGate>>> =
        std::sync::OnceLock::new();
    GATES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn next_save_seq(file: &Path) -> u64 {
    let mut gates = save_gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let gate = gates.entry(file.to_path_buf()).or_default();
    gate.latest_seq = gate.latest_seq.wrapping_add(1).max(1);
    gate.latest_seq
}

fn save_write_lock(file: &Path) -> std::sync::Arc<Mutex<()>> {
    let mut gates = save_gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::sync::Arc::clone(&gates.entry(file.to_path_buf()).or_default().write_lock)
}

fn is_latest_save_seq(file: &Path, seq: u64) -> bool {
    let gates = save_gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gates.get(file).is_none_or(|gate| seq >= gate.latest_seq)
}

/// Captured cache destination and sealing credentials for a channel's message
/// snapshot, resolved before spawning a blocking write so switching or removing
/// accounts cannot redirect an in-flight save into another account's directory
/// and older saves cannot overwrite newer snapshots.
#[derive(Clone)]
pub struct MessageSaveTarget {
    file: PathBuf,
    key: Key,
    login: String,
    seq: u64,
}

/// Captures the current account's message cache path and sealing key for
/// `channel` synchronously before offloading the write to a blocking thread.
pub fn message_save_target(channel: &str) -> Option<MessageSaveTarget> {
    let file = channel_file(channel)?;
    let key = current_key()?;
    let login = current_login()?;
    let seq = next_save_seq(&file);
    Some(MessageSaveTarget {
        file,
        key,
        login,
        seq,
    })
}

/// Writes `messages` to a previously captured [`MessageSaveTarget`] without
/// consulting the process-wide active account/login globals. Ephemeral and
/// logger-deleted messages are always excluded, and obsolete saves whose
/// sequence has been superseded are skipped.
pub fn save_messages_to(target: &MessageSaveTarget, messages: Vec<Message>) {
    let write_lock = save_write_lock(&target.file);
    let _write_guard = write_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !is_latest_save_seq(&target.file, target.seq) {
        return;
    }
    let kept: Vec<Message> = messages
        .into_iter()
        .filter(|message| !message.ephemeral && !message.deleted)
        .collect();
    let newest = &kept[kept.len().saturating_sub(CHANNEL_MESSAGES)..];
    let written = write_with(&target.file, |writer| {
        let mut sealing = sealed::seal(writer, &target.key, &target.login)?;
        serde_json::to_writer(&mut sealing, &newest)?;
        sealing.finish()?;
        Ok(())
    });
    if let Err(error) = written {
        tracing::warn!(%error, "could not save a Discord channel");
    }
}

/// Keeps a channel's newest [`CHANNEL_MESSAGES`] messages, oldest first. It
/// writes to disk, so the async side calls it off its threads.
pub fn save_messages(channel: &str, messages: Vec<Message>) {
    let Some(target) = message_save_target(channel) else {
        return;
    };
    save_messages_to(&target, messages);
}

/// Where a user's profile in a server is kept, or with [`PRIVATE`] outside
/// any. Ids are numbers, which keeps the name a plain file name.
///
/// [`PRIVATE`]: crate::ready::PRIVATE
fn profile_file(guild: &str, user: &str) -> Option<PathBuf> {
    let number = |id: &str| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
    let name = match guild {
        crate::ready::PRIVATE if number(user) => format!("{user}.json"),
        _ if number(user) && number(guild) => format!("{user}-{guild}.json"),
        _ => return None,
    };
    Some(profiles_directory()?.join(name))
}

/// The profile kept of a user in a server, or outside any, for this login.
/// It reads the disk, so the async side calls it off its threads.
pub(crate) fn profile(guild: &str, user: &str) -> Option<Profile> {
    let file = profile_file(guild, user)?;
    let profile = read_sealed(&file, "a saved Discord profile")?;
    // Shown now, so pruning keeps it longer.
    touch(&file);
    Some(profile)
}

/// Keeps a user's profile as [`profile`] reads it. It writes to disk, so the
/// async side calls it off its threads.
pub(crate) fn save_profile(guild: &str, user: &str, profile: &Profile) {
    let Some(file) = profile_file(guild, user) else {
        return;
    };
    let written = write_sealed(&file, profile);
    if let Err(error) = written {
        tracing::warn!(%error, "could not save a Discord profile");
    }
}

/// Where the picture at `url` is kept, if it's one Yapfast keeps: plain
/// when it's public on Discord's CDN, else encrypted. The media proxy signs
/// its addresses for a while; the signature isn't part of the key, so a
/// picture signed again is found.
fn picture_file(url: &str) -> Option<KeptPicture> {
    let (host, path) = url.split_once("://")?.1.split_once('/')?;
    let path = format!("/{path}");
    // The test server stands in for the media proxy.
    let proxied = host == "media.discordapp.net"
        || host.starts_with("images-ext-") && host.ends_with(".discordapp.net")
        || crate::client::test_server().is_some_and(|server| url.starts_with(server));
    let public = PICTURE_PATHS.iter().any(|kept| path.starts_with(kept));
    let name = hash(&unsigned(url));
    if public {
        Some(KeptPicture::Plain(pictures()?.join(name)))
    } else if proxied {
        Some(KeptPicture::Sealed(previews()?.join(name)))
    } else {
        None
    }
}

/// Whether the picture at `url` is kept on disk, without reading it: what a
/// prefetch checks before asking for one again.
pub fn picture_is_kept(url: &str) -> bool {
    picture_file(url).is_some_and(|kept| kept.file().is_file())
}

/// A picture kept on disk: plain, or encrypted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeptPicture {
    Plain(PathBuf),
    Sealed(PathBuf),
}

impl KeptPicture {
    fn file(&self) -> &Path {
        match self {
            Self::Plain(file) | Self::Sealed(file) => file,
        }
    }

    /// How long the picture is, without its encryption.
    pub fn length(&self) -> Option<u64> {
        let size = std::fs::metadata(self.file()).ok()?.len();
        match self {
            Self::Plain(_) => Some(size),
            Self::Sealed(_) => sealed::length(size),
        }
    }

    /// The picture, read as it's needed, from wherever it seeks.
    pub fn open(&self) -> std::io::Result<KeptReader> {
        Ok(match self {
            Self::Plain(file) => KeptReader::Plain(std::fs::File::open(file)?),
            Self::Sealed(file) => KeptReader::Sealed(open_sealed(file)?),
        })
    }

    /// The whole picture.
    fn read(&self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Plain(file) => std::fs::read(file),
            Self::Sealed(file) => {
                let mut opening = open_sealed(file)?;
                let mut data = Vec::with_capacity(opening.length() as usize);
                opening.read_to_end(&mut data)?;
                Ok(data)
            }
        }
    }

    /// Keeps `data` as the picture. Without a key, an encrypted one isn't.
    fn write(&self, data: &[u8]) -> anyhow::Result<()> {
        match self {
            Self::Plain(file) => write_bytes(file, data),
            Self::Sealed(file) => write_sealed_with(file, |sealing| Ok(sealing.write_all(data)?)),
        }
    }
}

/// A kept picture as it's read.
pub enum KeptReader {
    Plain(std::fs::File),
    Sealed(sealed::Opening<std::fs::File>),
}

impl KeptReader {
    /// How long the picture is, without its encryption.
    pub fn length(&self) -> Option<u64> {
        match self {
            Self::Plain(file) => file.metadata().ok().map(|kept| kept.len()),
            Self::Sealed(opening) => Some(opening.length()),
        }
    }
}

impl Read for KeptReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(file) => file.read(out),
            Self::Sealed(opening) => opening.read(out),
        }
    }
}

impl Seek for KeptReader {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        match self {
            Self::Plain(file) => file.seek(to),
            Self::Sealed(opening) => opening.seek(to),
        }
    }
}

/// `url` without the media proxy's signature: its `ex`, `is` and `hm`.
fn unsigned(url: &str) -> String {
    let Some((address, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            !["ex=", "is=", "hm="]
                .iter()
                .any(|signed| pair.starts_with(signed))
        })
        .collect();
    if kept.is_empty() {
        address.to_owned()
    } else {
        format!("{address}?{}", kept.join("&"))
    }
}

/// The picture at `url`, if it was kept.
pub(crate) async fn picture(url: &str) -> Option<Vec<u8>> {
    let kept = picture_file(url)?;
    tokio::task::spawn_blocking(move || {
        let data = kept.read().ok()?;
        // Shown lately, so pruning keeps it longer.
        touch(kept.file());
        Some(data)
    })
    .await
    .ok()?
}

/// The picture at `url` as it's kept, if it is.
pub fn kept_picture(url: &str) -> Option<KeptPicture> {
    picture_file(url).filter(|kept| kept.file().is_file())
}

/// Keeps the picture downloaded from `url`, if it's one Yapfast keeps, and
/// gives it back; none only when keeping it panicked.
pub(crate) async fn keep_picture(url: &str, data: Vec<u8>) -> Option<Vec<u8>> {
    let kept = picture_file(url).filter(|_| data.len() <= LARGEST_PICTURE);
    let Some(kept) = kept else {
        return Some(data);
    };
    let (data, written) = tokio::task::spawn_blocking(move || {
        let written = kept.write(&data);
        (data, written)
    })
    .await
    .ok()?;
    if let Err(error) = written {
        tracing::warn!(%error, "could not keep a Discord picture");
    }
    Some(data)
}

fn touch(file: &Path) {
    if let Ok(kept) = std::fs::File::options().write(true).open(file) {
        let _ = kept.set_modified(std::time::SystemTime::now());
    }
}

/// Deletes the least lately used files until those left take under three
/// quarters of `size` and number under three quarters of `count`, once
/// they pass either.
fn prune(directory: &Path, size: u64, count: usize) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut kept: Vec<_> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if is_gif_download(&path) || path.extension().is_some_and(|ext| ext == "partial") {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            Some((metadata.modified().ok()?, metadata.len(), path))
        })
        .collect();
    let mut total: u64 = kept.iter().map(|(_, length, _)| length).sum();
    let mut left = kept.len();
    if total <= size && left <= count {
        return;
    }
    kept.sort();
    for (_, length, path) in kept {
        if total <= size / 4 * 3 && left <= count.saturating_mul(3) / 4 {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= length;
            left -= 1;
        }
    }
}

/// Deletes everything kept for `user_id` without disturbing another active account.
pub fn forget_account(user_id: &str) {
    let active_matches = lock(&ACCOUNT).as_deref() == Some(user_id);
    if active_matches {
        forget();
        return;
    }
    if let Some(dir) = root_file().and_then(|root| account_dir_for(&root, user_id)) {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "could not delete kept Discord account files"),
        }
    }
}

/// Deletes everything kept for the current account, as when unlinking.
pub fn forget() {
    let account_dir = {
        let root = root_file();
        let account = lock(&ACCOUNT).clone();
        root.zip(account)
            .and_then(|(root, uid)| account_dir_for(&root, &uid))
    };
    if let Some(dir) = account_dir {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "could not delete kept Discord account files"),
        }
    } else {
        for file in [
            file(),
            favorite_gifs_file(),
            gif_home_answer_file(),
            sticker_packs_file(),
        ]
        .into_iter()
        .flatten()
        {
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(%error, "could not delete the saved Discord account"),
            }
        }
        for directory in [
            pictures(),
            previews(),
            gifs(),
            gif_home(),
            messages_directory(),
            profiles_directory(),
            videos(),
        ]
        .into_iter()
        .flatten()
        {
            match std::fs::remove_dir_all(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(%error, "could not delete kept Discord files"),
            }
        }
    }
    {
        let mut lists = lock(&LISTS);
        lists.0 = None;
        lists.1 = lists.1.wrapping_add(1);
    }
    *lock(&KEY) = None;
}

/// Writes the account to `file` as it goes, rather than all at once: as
/// JSON in memory, with a copy of the names, saving took 7-11 MiB every 20 s
/// on an account of 3,000 people.
fn save(
    file: &Path,
    snapshot: &Snapshot,
    names: &RwLock<Names>,
    lists: &[Arc<MemberList>],
) -> anyhow::Result<()> {
    let refs: Vec<&MemberList> = lists.iter().map(Arc::as_ref).collect();
    let saving = Saving {
        snapshot,
        names: LockedNames(names),
        lists: &refs,
    };
    write_sealed(file, &saving)
}

/// Writes beside `file`, readable only by this user, then swaps it in, so
/// it's never seen half written.
fn write_bytes(file: &Path, data: &[u8]) -> anyhow::Result<()> {
    write_with(file, |writer| Ok(writer.write_all(data)?))
}

/// Writes what `fill` puts in the writer as [`write_bytes`] does.
fn write_with(
    file: &Path,
    fill: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    static PARTIAL_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut partial_name = file.as_os_str().to_os_string();
    partial_name.push(format!(".{}.{seq}.partial", std::process::id()));
    let partial = PathBuf::from(partial_name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| {
        let mut writer = std::io::BufWriter::new(open_in_folder(&options, &partial)?);
        fill(&mut writer)?;
        writer.flush()?;
        drop(writer);
        std::fs::rename(&partial, file)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    } else {
        maybe_prune_runtime();
    }
    result
}

/// Opens `file` with `options`, making its folder first if it's gone: one
/// made at the start, or the whole data folder, can be deleted while Yapfast
/// runs, by a cleaner, and every save after would fail.
pub(crate) fn open_in_folder(
    options: &std::fs::OpenOptions,
    file: &Path,
) -> std::io::Result<std::fs::File> {
    match options.open(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            options.open(file)
        }
        opened => opened,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        marked::{ChannelMarks, MarkedServer, ServerMarks},
        ready::{Channel, Server},
        service::{Account, Conversation},
    };

    const KEY: Key = [1; 32];

    // Serialized because the cache path, login and encryption key are process globals.
    #[test]
    fn keeps_the_account_messages_and_pictures_for_their_login() {
        let _guard = lock(&TEST_LOCK);
        let directory =
            std::env::temp_dir().join(format!("yapfast-discord-cache-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        keep_in(directory.join("discord-account.json"));
        assert!(
            load("token", Some(KEY)).snapshot.servers.is_empty(),
            "nothing yet"
        );
        let snapshot = Snapshot {
            status: Status::Online,
            user_id: Some("1".into()),
            account: Some(Account {
                username: String::new(),
                name: "Alice".into(),
                avatar: "a.png".into(),
                decoration: None,
                nameplate: None,
                premium_type: 0,
                mfa_enabled: false,
                has_email: true,
                nsfw_allowed: false,
                nsfw_commands_in_dms: false,
                ..Default::default()
            }),
            servers: vec![MarkedServer::marked(
                Server {
                    id: "10".into(),
                    name: "Server".into(),
                    text_channels: vec![Channel {
                        id: "11".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ServerMarks {
                    muted: true,
                    ..Default::default()
                },
                |_| ChannelMarks {
                    unread: true,
                    mentions: 2,
                    ..Default::default()
                },
            )],
            conversations: vec![Arc::new(Conversation {
                id: "20".into(),
                call: true,
                ..Default::default()
            })],
            ..Default::default()
        };
        let mut names = Names::default();
        names.learn_member(
            "10",
            &json!({"user": {"id": "2", "global_name": "Bob"}, "nick": "Bobby", "roles": ["30"]}),
        );
        save(&file().unwrap(), &snapshot, &RwLock::new(names), &[]).unwrap();
        let shown = load("token", Some(KEY));
        assert_eq!(shown.snapshot.status, Status::Connecting);
        assert_eq!(shown.snapshot.account.unwrap().name, "Alice");
        assert_eq!(shown.snapshot.servers[0].name, "Server");
        // With what's this account's there, in the server's own object.
        assert_eq!(shown.snapshot.servers, snapshot.servers);
        assert!(
            !shown.snapshot.conversations[0].call,
            "calls are over by now"
        );
        assert_eq!(shown.names.name("10", "2"), Some("Bobby"));
        // Encrypted: not readable on disk, nor with another key.
        let written = std::fs::read(file().unwrap()).unwrap();
        assert!(!written.windows(5).any(|window| window == b"Alice"));
        assert!(load("token", Some([2; 32])).snapshot.servers.is_empty());
        assert!(load("token", None).snapshot.servers.is_empty());
        load("token", Some(KEY));

        // A channel's newest messages.
        let message = |id: u64| Message {
            id: id.to_string(),
            channel_id: "40".into(),
            content: format!("message {id}"),
            ..Default::default()
        };
        save_messages(
            "40",
            (1..=CHANNEL_MESSAGES as u64 + 5).map(message).collect(),
        );
        let kept = messages("40");
        assert_eq!(kept.len(), CHANNEL_MESSAGES);
        assert_eq!(kept[0].id, "6", "the oldest go");
        assert!(messages("../40").is_empty() && messages("41").is_empty());
        // A channel kept before Yapfast encrypted them goes.
        let earlier = messages_directory().unwrap().join("41.json");
        std::fs::write(&earlier, br#"{"login":"","messages":[]}"#).unwrap();
        unsealed(
            std::iter::empty(),
            [&messages_directory().unwrap(), &directory.join("none")],
        );
        assert!(!earlier.exists() && channel_file("40").unwrap().exists());

        // Profiles, in a server and outside any.
        let bob = |name: &str| Profile {
            user_id: "2".into(),
            name: name.into(),
            ..Default::default()
        };
        save_profile("10", "2", &bob("Bobby"));
        save_profile(crate::ready::PRIVATE, "2", &bob("Bob"));
        assert_eq!(profile("10", "2"), Some(bob("Bobby")));
        assert_eq!(profile(crate::ready::PRIVATE, "2"), Some(bob("Bob")));
        assert_eq!(profile("11", "2"), None);
        assert_eq!(profile("10", "../2"), None);

        // The favourite GIFs.
        assert_eq!(favorite_gifs(), None);
        let favorite = crate::gifs::Favorite {
            url: "https://klipy.com/gifs/cat-1".into(),
            src: "https://static.klipy.com/cat.webp".into(),
            width: 200,
            height: 100,
            order: 1,
            ..Default::default()
        };
        keep_favorite_gifs(std::slice::from_ref(&favorite));
        assert_eq!(favorite_gifs(), Some(vec![favorite]));
        // Their thumbnails, made from a download or written.
        let (gif, video) = (
            "https://media.tenor.com/a.gif",
            "https://media.tenor.com/b.mp4",
        );
        assert_eq!(kept_gif(gif), None);
        let (downloaded, mut file) = gif_download(gif).unwrap();
        std::io::Write::write_all(&mut file, b"gif").unwrap();
        drop(file);
        let kept = keep_gif(gif, KeptGif::File(&downloaded)).unwrap();
        assert!(!downloaded.exists());
        assert_eq!(kept_gif(gif), Some(kept.clone()));
        assert_eq!(std::fs::read(&kept).unwrap(), b"gif");
        keep_gif(video, KeptGif::Bytes(b"webm")).unwrap();
        assert_eq!(std::fs::read(kept_gif(video).unwrap()).unwrap(), b"webm");

        // Avatars and the media proxy's previews are kept, whatever their
        // signature; attachments' own files aren't.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let avatar = "https://cdn.discordapp.com/avatars/1/abc.png?size=128";
            let preview =
                "https://media.discordapp.net/attachments/2/3/a.png?ex=1&is=2&hm=3&width=400";
            let resigned =
                "https://media.discordapp.net/attachments/2/3/a.png?ex=7&is=8&hm=9&width=400";
            let original = "https://cdn.discordapp.com/attachments/2/3/a.png";
            keep_picture(avatar, b"avatar".to_vec()).await;
            keep_picture(preview, b"preview".to_vec()).await;
            keep_picture(original, b"original".to_vec()).await;
            assert_eq!(picture(avatar).await.as_deref(), Some(&b"avatar"[..]));
            assert_eq!(picture(resigned).await.as_deref(), Some(&b"preview"[..]));
            assert_eq!(picture(original).await, None);
            // The preview is encrypted; the avatar, public, isn't.
            let (Some(KeptPicture::Plain(avatar)), Some(kept)) =
                (kept_picture(avatar), kept_picture(preview))
            else {
                panic!("the avatar is plain");
            };
            assert_eq!(std::fs::read(avatar).unwrap(), b"avatar");
            assert!(matches!(kept, KeptPicture::Sealed(_)));
            assert!(
                !std::fs::read(kept.file())
                    .unwrap()
                    .windows(7)
                    .any(|window| window == b"preview")
            );
            assert_eq!(kept.length(), Some(7));
            let mut opened = kept.open().unwrap();
            opened.seek(std::io::SeekFrom::Start(3)).unwrap();
            let mut rest = String::new();
            opened.read_to_string(&mut rest).unwrap();
            assert_eq!(rest, "view");
        });

        // Discord refreshed the login: what's kept is the new one's.
        relogin("token", "refreshed");
        assert_eq!(
            load("refreshed", Some(KEY)).snapshot.servers[0].name,
            "Server"
        );
        assert_eq!(messages("40").len(), CHANNEL_MESSAGES);
        assert_eq!(profile("10", "2"), Some(bob("Bobby")));
        assert!(favorite_gifs().is_some());
        assert!(load("token", Some(KEY)).snapshot.servers.is_empty());

        // Another login sees none of it.
        assert!(load("another", Some(KEY)).snapshot.servers.is_empty());
        assert!(messages("40").is_empty());
        assert_eq!(profile("10", "2"), None);
        assert_eq!(favorite_gifs(), None);
        load("token", Some(KEY));
        keep_gif_home_answer(&KeptHome::default());
        keep_sticker_packs(vec![]);
        assert!(sticker_packs().is_some());
        std::fs::create_dir_all(gif_home().unwrap()).unwrap();
        forget();
        assert!(load("token", Some(KEY)).snapshot.servers.is_empty());
        assert!(messages("40").is_empty());
        assert_eq!(favorite_gifs(), None);
        assert!(!pictures().unwrap().exists() && !previews().unwrap().exists());
        assert!(!profiles_directory().unwrap().exists());
        assert_eq!(kept_gif(gif), None);
        assert!(!gif_home().unwrap().exists());
        assert_eq!(gif_home_answer(), None);
        assert!(
            sticker_packs().is_none(),
            "unlinking deletes the sticker packs"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn keeps_the_home_and_shows_it_for_a_day() {
        let file = std::env::temp_dir().join(format!(
            "yapfast-discord-gif-home-{}.json",
            std::process::id()
        ));
        let home = KeptHome {
            fetched: 1_700_000_000_000,
            terms: vec![KeptTerm {
                name: "happy".into(),
                src: "https://static.klipy.com/happy.webp".into(),
            }],
            preview: Some(KeptHomeGif {
                url: "https://klipy.com/gifs/trend".into(),
                src: "https://static.klipy.com/trend.webp".into(),
                ..Default::default()
            }),
        };
        write_home(&file, &home);
        assert_eq!(read_home(&file), Some(home.clone()));
        // A day makes it stale; a moment ago does not.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        assert!(gif_home_is_fresh(now), "an answer from now is fresh");
        assert!(
            !gif_home_is_fresh(now.saturating_sub(GIF_HOME_FRESH)),
            "one from a day ago is not"
        );
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn keeps_only_the_thumbnails_of_the_favourites_it_is_given() {
        let one = "https://media.tenor.com/one.gif";
        let two = "https://media.tenor.com/two.gif";
        let directory =
            std::env::temp_dir().join(format!("yapfast-discord-favourites-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let kept = |url: &str| directory.join(hash(url));
        std::fs::write(kept(one), [1, 2, 3]).unwrap();
        std::fs::write(kept(two), [4, 5, 6]).unwrap();
        let downloading = kept(one).with_extension("7.download");
        std::fs::write(&downloading, [7]).unwrap();
        std::fs::write(kept(one).with_extension("skip"), []).unwrap();
        std::fs::write(kept(two).with_extension("skip"), []).unwrap();
        // One nobody favourites any more goes; a download in progress doesn't.
        retain_gifs_in(&directory, &[one.to_owned()]);
        assert!(kept(one).is_file(), "a favourite's thumbnail stays");
        assert!(!kept(two).exists(), "an unfavourited one goes");
        assert!(downloading.is_file(), "a download stays");
        assert!(
            kept(one).with_extension("skip").is_file(),
            "a favourite's note stays"
        );
        assert!(
            !kept(two).with_extension("skip").exists(),
            "an unfavourited one's goes"
        );
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn saves_again_after_its_folder_is_deleted() {
        let data =
            std::env::temp_dir().join(format!("yapfast-discord-deleted-{}", std::process::id()));
        let file = data.join("discord-pictures").join("picture");
        write_bytes(&file, b"one").unwrap();
        std::fs::remove_dir_all(&data).unwrap();
        write_bytes(&file, b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn prunes_the_least_lately_used_files() {
        let directory =
            std::env::temp_dir().join(format!("yapfast-discord-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let now = std::time::SystemTime::now();
        for (index, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
            let file = directory.join(name);
            std::fs::write(&file, [0; 100]).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(now - Duration::from_secs(100 - index as u64 * 10))
                .unwrap();
        }
        let left = || {
            let mut left: Vec<_> = std::fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };
        // Over 480 bytes, down to 360: the two oldest go.
        prune(&directory, 480, usize::MAX);
        assert_eq!(left(), ["c", "d", "e"]);
        // Over 2 files, down to 1.
        prune(&directory, u64::MAX, 2);
        assert_eq!(left(), ["e"]);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn keeps_the_sticker_packs_and_tells_when_they_go_stale() {
        let file = std::env::temp_dir().join(format!(
            "yapfast-discord-sticker-packs-{}.json",
            std::process::id()
        ));
        let packs = vec![crate::stickers::Collection {
            id: "1".into(),
            name: "Wumpus".into(),
            stickers: vec![crate::stickers::Sticker {
                id: "10".into(),
                name: "Wave".into(),
                format: 1,
                unavailable: false,
            }],
        }];
        write_packs(&file, packs.clone());
        let kept = read_packs(&file).expect("the packs read back");
        assert_eq!(kept.packs, packs);
        assert!(
            sticker_packs_are_fresh(kept.fetched),
            "packs from a moment ago are fresh"
        );
        assert!(
            !sticker_packs_are_fresh(kept.fetched.saturating_sub(STICKER_PACKS_FRESH + 1)),
            "one from over a day ago is stale"
        );
        std::fs::remove_file(&file).ok();
    }

    #[test]
    fn ephemeral_updates_do_not_rewrite_account_cache_while_persistent_ones_do() {
        let _guard = lock(&TEST_LOCK);
        let directory = std::env::temp_dir().join(format!(
            "yapfast-discord-cache-throttle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let account_file = directory.join("discord-account.json");
        keep_in(account_file.clone());
        load("token-throttle", Some(KEY));
        keep_lists(Vec::new());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let names = Arc::new(RwLock::new(Names::default()));
            let mut snapshot = Snapshot {
                status: Status::Online,
                user_id: Some("1".into()),
                persistent_version: 1,
                ..Default::default()
            };
            let (tx, rx) = watch::channel(Arc::new(snapshot.clone()));
            let keeper = tokio::spawn(keep_with_delay(
                rx,
                names.clone(),
                Duration::from_millis(25),
            ));
            tokio::task::yield_now().await;

            // 1. Initial Online state writes once.
            tx.send(Arc::new(snapshot.clone())).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !account_file.is_file() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "initial Online snapshot should write discord-account.json"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            std::fs::remove_file(&account_file).unwrap();

            // 2. Repeated ephemeral updates leave persistent_version unchanged -> zero writes.
            for step in 0..5u32 {
                snapshot.playing = Some(Arc::new(crate::own_activity::Playing {
                    rpc_timing: None,
                    name: format!("Game {step}"),
                    started_ms: None,
                    activity: None,
                }));
                tx.send(Arc::new(snapshot.clone())).unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(75)).await;
            assert!(
                !account_file.exists(),
                "ephemeral Snapshot updates must not rewrite discord-account.json"
            );

            // 3. A name change triggers a write even without persistent_version changing.
            {
                let mut locked = names.write().unwrap();
                locked.learn_user(&json!({"id": "2", "username": "bob"}));
            }
            tx.send(Arc::new(snapshot.clone())).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !account_file.is_file() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Names mutation should write discord-account.json"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            std::fs::remove_file(&account_file).unwrap();

            // 4. Clean shutdown flushes pending persistent changes immediately without extra
            //    ephemeral-only writes.
            snapshot.persistent_version += 1;
            tx.send(Arc::new(snapshot.clone())).unwrap();
            tokio::task::yield_now().await;
            drop(tx);
            keeper.await.unwrap();
            assert!(
                account_file.is_file(),
                "shutdown should flush pending persistent changes"
            );
        });

        forget();
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn captured_message_save_target_does_not_leak_into_switched_account() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let directory =
            std::env::temp_dir().join(format!("yapfast-cache-target-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        keep_in(directory.join("discord-account.json"));

        set_account(Some("1001"));
        load("token-account-a", Some(KEY));
        let target_a = message_save_target("999").expect("target for account A");

        // Switch active account to B before the blocking save runs.
        set_account(Some("2002"));
        load("token-account-b", Some(KEY));

        save_messages_to(
            &target_a,
            vec![Message {
                id: "1".into(),
                channel_id: "999".into(),
                author_id: "1001".into(),
                author: "alice".into(),
                content: "secret from account A".into(),
                ..Default::default()
            }],
        );

        // Account B must NOT see Account A's message.
        assert!(messages("999").is_empty());

        // Account A still has its saved message.
        set_account(Some("1001"));
        load("token-account-a", Some(KEY));
        let loaded = messages("999");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].content, "secret from account A");

        set_account(None);
        forget();
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn deleted_and_ephemeral_messages_are_excluded_from_cache_restore_and_stale_saves() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let directory = std::env::temp_dir().join(format!(
            "yapfast-cache-logger-privacy-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        keep_in(directory.join("discord-account.json"));

        set_account(Some("3003"));
        load("token-privacy", Some(KEY));

        let live = Message {
            id: "1".into(),
            channel_id: "777".into(),
            author_id: "3003".into(),
            author: "alice".into(),
            content: "normal message".into(),
            ..Default::default()
        };
        let deleted = Message {
            id: "2".into(),
            channel_id: "777".into(),
            author_id: "3003".into(),
            author: "alice".into(),
            content: "secret deleted".into(),
            deleted: true,
            ..Default::default()
        };
        let ephemeral = Message {
            id: "3".into(),
            channel_id: "777".into(),
            author_id: "3003".into(),
            author: "bot".into(),
            content: "ephemeral answer".into(),
            ephemeral: true,
            ..Default::default()
        };

        // 1. New disk cache excludes deleted and ephemeral messages.
        save_messages(
            "777",
            vec![live.clone(), deleted.clone(), ephemeral.clone()],
        );
        let (restored, stripped) = messages_sanitized("777");
        assert!(!stripped);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, "1");

        // 2. Legacy cache file containing a deleted entry is filtered on restore
        //    and flagged for clean rewrite.
        let file = channel_file("777").expect("channel file");
        let legacy = vec![live.clone(), deleted.clone()];
        write_with(&file, |writer| {
            let mut sealing =
                sealed::seal(writer, &current_key().unwrap(), &current_login().unwrap())?;
            serde_json::to_writer(&mut sealing, &legacy)?;
            sealing.finish()?;
            Ok(())
        })
        .unwrap();
        let (sanitized, was_stripped) = messages_sanitized("777");
        assert!(was_stripped);
        assert_eq!(sanitized.len(), 1);
        assert_eq!(sanitized[0].id, "1");

        // 3. Stale async save target cannot overwrite a newer save.
        let stale_target = message_save_target("777").unwrap();
        let newer_target = message_save_target("777").unwrap();
        save_messages_to(&newer_target, vec![live.clone()]);
        let stale_msg = Message {
            id: "9".into(),
            channel_id: "777".into(),
            author_id: "3003".into(),
            author: "alice".into(),
            content: "pre-delete content".into(),
            ..Default::default()
        };
        save_messages_to(&stale_target, vec![live.clone(), stale_msg]);
        let after_stale = messages("777");
        assert_eq!(after_stale.len(), 1);
        assert_eq!(after_stale[0].id, "1");

        set_account(None);
        forget();
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn concurrent_write_with_uses_unique_partial_files() {
        let directory = std::env::temp_dir().join(format!(
            "yapfast-cache-concurrent-write-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let target = directory.join("item.bin");

        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for idx in 0..4usize {
            let barrier = Arc::clone(&barrier);
            let target = target.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for iter in 0..10usize {
                    let payload = format!("worker-{idx}-iter-{iter}");
                    write_bytes(&target, payload.as_bytes()).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert!(target.is_file());
        let leftovers: Vec<_> = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "partial"))
            .collect();
        assert!(leftovers.is_empty(), "no .partial files should remain");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn prune_current_dirs_cleans_gif_home_stale_downloads() {
        let _guard = lock(&TEST_LOCK);
        let directory = std::env::temp_dir().join(format!(
            "yapfast-cache-gif-home-prune-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        keep_in(directory.join("discord-account.json"));
        let home_dir = gif_home().unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        let stale_dl = home_dir.join("stale.download");
        let kept = home_dir.join("kept");
        std::fs::write(&stale_dl, b"partial").unwrap();
        std::fs::write(&kept, b"ok").unwrap();

        prune_current_dirs();
        for _ in 0..50 {
            if !stale_dl.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !stale_dl.exists(),
            "stale gif-home download should be pruned"
        );
        assert!(kept.is_file(), "valid gif-home file should remain");
        let _ = std::fs::remove_dir_all(&directory);
    }
}
