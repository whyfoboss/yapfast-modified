//! The open channel and those open lately, and who is typing in them.

use super::*;
use std::{collections::VecDeque, sync::Mutex};

/// Decoded previews shared by all recent channels. Active rows hold their
/// own handles; closing a channel leaves only this bounded cache owning pixels.
#[derive(Default)]
pub(super) struct PreviewCache {
    pictures: VecDeque<(String, Arc<Picture>)>,
    bytes: usize,
}

pub(super) const PREVIEW_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub(super) type SharedPreviews = Arc<Mutex<PreviewCache>>;

/// Bounded number of search-hit attachment records retained across pages in
/// one search session (active page + `SEARCH_PAGE_CACHE_CAP` cached pages).
pub(super) const FOUND_SEARCH_CAP: usize =
    (crate::application::SEARCH_PAGE_CACHE_CAP + 1) * crate::application::SEARCH_PAGE as usize;

/// Bounded number of channels whose pin attachment metadata stays cached.
pub(super) const FOUND_PINS_ROOMS_CAP: usize = 8;

/// Attachment metadata retained for currently displayed search results and pins
/// so opening thumbnails or saving files works even from unopened channels.
#[derive(Default)]
pub(super) struct FoundAttachments {
    pub(super) search_generation: u64,
    pub(super) search_order: VecDeque<(String, String)>,
    pub(super) search: HashMap<(String, String), Vec<yapfast_discord::message::Attachment>>,
    pub(super) pin_rooms: VecDeque<String>,
    pub(super) pins: HashMap<(String, String), Vec<yapfast_discord::message::Attachment>>,
}

impl FoundAttachments {
    pub(super) fn replace_pins(
        &mut self,
        room: String,
        entries: Vec<(String, Vec<yapfast_discord::message::Attachment>)>,
    ) {
        self.pins.retain(|(r, _), _| r != &room);
        if let Some(pos) = self.pin_rooms.iter().position(|r| r == &room) {
            self.pin_rooms.remove(pos);
        }
        if !entries.is_empty() {
            for (item, atts) in entries {
                self.pins.insert((room.clone(), item), atts);
            }
            self.pin_rooms.push_back(room);
            while self.pin_rooms.len() > FOUND_PINS_ROOMS_CAP {
                if let Some(evicted) = self.pin_rooms.pop_front() {
                    self.pins.retain(|(r, _), _| r != &evicted);
                }
            }
        }
        if self.pins.capacity() > self.pins.len().saturating_mul(2) + 32 {
            self.pins.shrink_to_fit();
        }
    }
    pub(super) fn begin_generation(&mut self, generation: u64) {
        if generation > self.search_generation {
            self.search_generation = generation;
            self.search.clear();
            self.search_order.clear();
        }
    }

    pub(super) fn record_search(
        &mut self,
        generation: u64,
        key: (String, String),
        attachments: Vec<yapfast_discord::message::Attachment>,
    ) {
        if generation < self.search_generation {
            return;
        }
        if generation > self.search_generation {
            self.search_generation = generation;
            self.search.clear();
            self.search_order.clear();
        }
        if let Some(pos) = self
            .search_order
            .iter()
            .position(|existing| existing == &key)
        {
            self.search_order.remove(pos);
        }
        self.search_order.push_back(key.clone());
        self.search.insert(key, attachments);
        while self.search_order.len() > FOUND_SEARCH_CAP {
            if let Some(evicted) = self.search_order.pop_front() {
                self.search.remove(&evicted);
            }
        }
    }

    pub(super) fn clear_search(&mut self) {
        self.search.clear();
        self.search.shrink_to_fit();
        self.search_order.clear();
        self.search_order.shrink_to_fit();
        self.search_generation = self.search_generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod found_attachment_tests {
    use super::*;

    #[test]
    fn found_attachments_retains_pages_in_same_generation_and_bounds_cap() {
        let mut store = FoundAttachments::default();
        store.begin_generation(1);
        store.record_search(1, ("r".into(), "d:0".into()), Vec::new());
        // Page 2 of the same generation preserves page 1 entries.
        store.record_search(1, ("r".into(), "d:25".into()), Vec::new());
        assert_eq!(store.search_generation, 1);
        assert!(store.search.contains_key(&("r".into(), "d:0".into())));
        assert!(store.search.contains_key(&("r".into(), "d:25".into())));

        // Stale generation is ignored.
        store.record_search(0, ("r".into(), "d:old".into()), Vec::new());
        assert!(!store.search.contains_key(&("r".into(), "d:old".into())));

        // Bounded to FOUND_SEARCH_CAP entries.
        for i in 0..(FOUND_SEARCH_CAP + 10) {
            store.record_search(1, ("r".into(), format!("d:cap:{i}")), Vec::new());
        }
        assert_eq!(store.search.len(), FOUND_SEARCH_CAP);
        assert_eq!(store.search_order.len(), FOUND_SEARCH_CAP);

        // New generation clears previous session.
        store.begin_generation(2);
        assert_eq!(store.search_generation, 2);
        assert!(store.search.is_empty());

        store.record_search(2, ("r".into(), "d:100".into()), Vec::new());
        store.clear_search();
        assert_eq!(store.search_generation, 3);
        assert!(store.search.is_empty());
    }
}

pub(super) type SharedFoundAttachments = Arc<Mutex<FoundAttachments>>;

impl PreviewCache {
    pub(super) fn get(&mut self, url: &str) -> Option<Arc<Picture>> {
        let index = self.pictures.iter().position(|(key, _)| key == url)?;
        let kept = self.pictures.remove(index).unwrap();
        let picture = kept.1.clone();
        self.pictures.push_back(kept);
        Some(picture)
    }

    pub(super) fn insert(&mut self, url: String, picture: Arc<Picture>) {
        if let Some(index) = self.pictures.iter().position(|(key, _)| key == &url) {
            self.bytes -= self.pictures.remove(index).unwrap().1.rgba.len();
        }
        let bytes = picture.rgba.len();
        if bytes > PREVIEW_CACHE_BYTES {
            return;
        }
        while self.bytes + bytes > PREVIEW_CACHE_BYTES {
            self.bytes -= self.pictures.pop_front().unwrap().1.rgba.len();
        }
        self.bytes += bytes;
        self.pictures.push_back((url, picture));
    }
}

pub(super) type TypingEntry = (String, Option<u32>, Instant);

/// RAII guard aborting any active background chat export task on drop without
/// making [`Channels`] itself implement `Drop` (preserving struct-update syntax).
#[derive(Default)]
pub(super) struct ExportTask(Option<tokio::task::AbortHandle>);

impl ExportTask {
    pub(super) fn cancel(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }

    pub(super) fn replace(&mut self, handle: tokio::task::AbortHandle) {
        self.cancel();
        self.0 = Some(handle);
    }
}

impl Drop for ExportTask {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The open channel and those open lately, kept so going back to one shows
/// it at once. Closed channels follow live events too, and the latest page
/// loads again when one opens, for what they missed.
#[derive(Default)]
pub struct Channels {
    pub(super) open: Option<OpenChannel>,
    /// A thread shown beside the open channel, kept as live as it.
    pub(super) aside: Option<OpenChannel>,
    /// Newest last.
    pub(super) recent: Vec<OpenChannel>,
    pub(super) previews: SharedPreviews,
    pub(super) found_attachments: SharedFoundAttachments,
    /// Who is typing in each channel, by user id, with their name, optional role colour, and until when.
    pub(super) typing: HashMap<String, HashMap<String, TypingEntry>>,
    /// Where this account last told Discord it's typing, and when.
    pub(super) typed: Option<(String, Instant)>,
    /// Counts member searches, so one typed over before it went is dropped.
    pub(super) searches: Arc<std::sync::atomic::AtomicU64>,
    pub logger: super::logger::MessageLogger,
    /// In-flight blocking cache saves spawned for this account's channels.
    pub(super) pending_saves: tokio::task::JoinSet<()>,
    /// Abort handle for any active background full-history export pagination task.
    pub(super) export_task: ExportTask,
}

/// How long a member search waits for more typing before it goes to Discord.
pub(super) const SEARCH_PAUSE: Duration = Duration::from_millis(300);

impl Channels {
    /// Aborts any in-flight background full-history export task.
    pub(super) fn cancel_export(&mut self) {
        self.export_task.cancel();
    }

    /// Forgets who stopped typing in `room`, and says who still is.
    pub(super) fn typing_changed(&mut self, room: &str, events: &UnboundedSender<Event>) {
        let now = Instant::now();
        let mut names = Vec::new();
        let mut colors = Vec::new();
        if let Some(typing) = self.typing.get_mut(room) {
            typing.retain(|_, (_, _, until)| *until > now);
            names = typing.values().map(|(name, _, _)| name.clone()).collect();
            names.sort();
            colors = typing
                .values()
                .filter_map(|(name, color, _)| Some((name.clone(), (*color)?)))
                .collect();
            if typing.is_empty() {
                self.typing.remove(room);
            }
        }
        let _ = events.send(Event::Typing {
            room: room.to_owned(),
            names,
        });
        let _ = events.send(Event::TypingColors {
            room: room.to_owned(),
            colors,
        });
    }

    pub(super) fn close(&mut self) {
        let channel = self.open.take();
        self.keep(channel);
    }

    /// Stops showing the thread beside the open channel.
    pub(super) fn close_aside(&mut self) {
        let channel = self.aside.take();
        self.keep(channel);
    }

    /// Keeps a channel that closed among the recent ones.
    fn keep(&mut self, channel: Option<OpenChannel>) {
        if let Some(mut channel) = channel {
            channel.shelve();
            self.recent.push(channel);
            if self.recent.len() > KEPT_CHANNELS {
                let mut gone = self.recent.remove(0);
                let changes = gone.take_changes();
                self.spawn_save(changes);
                if self.recent.capacity() > KEPT_CHANNELS * 2 + 4 {
                    self.recent.shrink_to_fit();
                }
            }
        }
    }

    /// Applies a live event to the closed channels. Each keeps only its
    /// newest messages, as on closing; a busy one would otherwise grow for
    /// the whole session. Returns any logger evictions to propagate across
    /// open, aside, and other recent channels.
    pub(super) fn follow(&mut self, event: &Live) -> Vec<super::logger::LoggerInvalidation> {
        let mut evicted = Vec::new();
        let logger = &mut self.logger;
        for kept in &mut self.recent {
            let (changed, ev) = kept.live_with_logger_invalidations(event, Some(logger));
            if changed {
                kept.trim();
            }
            evicted.extend(ev);
        }
        evicted
    }

    /// Live events went by without them, so every channel loads its latest
    /// page again when it next opens.
    pub(super) fn missed(&mut self) {
        for channel in self
            .open
            .iter_mut()
            .chain(&mut self.aside)
            .chain(&mut self.recent)
        {
            channel.missed();
        }
    }

    /// Puts the newest messages of the channels that changed on disk.
    pub(super) fn save(&mut self) {
        let mut pending = Vec::new();
        for channel in self
            .open
            .iter_mut()
            .chain(&mut self.aside)
            .chain(&mut self.recent)
        {
            if let Some(changes) = channel.take_changes() {
                pending.push(changes);
            }
        }
        for changes in pending {
            self.spawn_save(Some(changes));
        }
    }

    fn spawn_save(&mut self, saved: Option<(String, Vec<Message>)>) {
        while self.pending_saves.try_join_next().is_some() {}
        if let Some((channel, messages)) = saved
            && let Some(target) = yapfast_discord::cache::message_save_target(&channel)
        {
            self.pending_saves.spawn_blocking(move || {
                yapfast_discord::cache::save_messages_to(&target, messages)
            });
        }
    }

    /// Drops unsaved dirty changes and waits for any already-running cache
    /// write to finish before the account's cache directory is removed.
    pub(super) async fn discard_pending_saves(&mut self) {
        for channel in self
            .open
            .iter_mut()
            .chain(&mut self.aside)
            .chain(&mut self.recent)
        {
            let _ = channel.take_changes();
        }
        self.pending_saves.abort_all();
        while self.pending_saves.join_next().await.is_some() {}
    }

    pub(super) fn reopen(&mut self, room: &str) -> Option<OpenChannel> {
        let index = self
            .recent
            .iter()
            .position(|channel| channel.room == room)?;
        Some(self.recent.remove(index))
    }

    #[cfg(test)]
    pub(super) fn get_mut(&mut self, room: &str) -> Option<&mut OpenChannel> {
        self.get_mut_with_logger(room).0
    }

    pub(super) fn get_mut_with_logger(
        &mut self,
        room: &str,
    ) -> (Option<&mut OpenChannel>, &mut super::logger::MessageLogger) {
        let channel = self
            .open
            .iter_mut()
            .chain(&mut self.aside)
            .chain(&mut self.recent)
            .find(|channel| channel.room == room);
        (channel, &mut self.logger)
    }

    /// The open channel, or the thread beside it, if it's `room`.
    pub(super) fn shown_mut(&mut self, room: &str) -> Option<&mut OpenChannel> {
        self.open
            .iter_mut()
            .chain(&mut self.aside)
            .find(|channel| channel.room == room)
    }

    /// Whether `room` is on screen: the open channel or the thread beside it.
    pub(super) fn is_open(&self, room: &str) -> bool {
        self.open
            .iter()
            .chain(&self.aside)
            .any(|channel| channel.room == room)
    }

    /// Finds an attachment metadata record across active/recent channels, search results, or pins.
    pub(super) fn find_attachment(
        &self,
        room: &str,
        item: &str,
        index: usize,
    ) -> Option<yapfast_discord::message::Attachment> {
        if let Some(att) = self
            .open
            .iter()
            .chain(&self.aside)
            .chain(&self.recent)
            .filter(|ch| ch.room == room)
            .find_map(|ch| ch.attachment(item, index).cloned())
        {
            return Some(att);
        }
        let guard = self
            .found_attachments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (room.to_owned(), item.to_owned());
        guard
            .search
            .get(&key)
            .or_else(|| guard.pins.get(&key))
            .and_then(|atts| atts.get(index))
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(bytes: usize) -> Arc<Picture> {
        Arc::new(Picture {
            rgba: crate::chat::Pixels::new(0, 0, vec![0; bytes]),
            ..Default::default()
        })
    }

    #[test]
    fn previews_evict_by_bytes_and_recent_use_without_invalidating_visible_handles() {
        let mut cache = PreviewCache::default();
        let first = picture(PREVIEW_CACHE_BYTES / 2);
        let weak = Arc::downgrade(&first);
        cache.insert("first".into(), first.clone());
        cache.insert("second".into(), picture(PREVIEW_CACHE_BYTES / 2));
        assert!(Arc::ptr_eq(&first, &cache.get("first").unwrap()));
        cache.insert("third".into(), picture(PREVIEW_CACHE_BYTES / 2));
        assert!(
            cache.get("second").is_none(),
            "least recently used leaves first"
        );
        cache.insert("fourth".into(), picture(PREVIEW_CACHE_BYTES / 2));
        assert!(cache.get("first").is_none());
        assert!(
            weak.upgrade().is_some(),
            "a visible row still owns its handle"
        );
        drop(first);
        assert!(
            weak.upgrade().is_none(),
            "eviction releases the cache's ownership"
        );
        assert_eq!(cache.bytes, PREVIEW_CACHE_BYTES);
        cache.insert("third".into(), picture(64));
        assert_eq!(cache.bytes, PREVIEW_CACHE_BYTES / 2 + 64);
        cache.insert("oversized".into(), picture(PREVIEW_CACHE_BYTES + 1));
        assert!(cache.get("oversized").is_none());
        assert_eq!(cache.bytes, PREVIEW_CACHE_BYTES / 2 + 64);
    }

    #[test]
    fn found_attachments_pins_evicts_oldest_rooms_past_cap() {
        let mut found = FoundAttachments::default();
        for i in 0..(FOUND_PINS_ROOMS_CAP + 4) {
            let room = format!("discord:1:{i}");
            found.replace_pins(room, vec![(format!("d:{i}"), vec![])]);
        }
        assert_eq!(found.pin_rooms.len(), FOUND_PINS_ROOMS_CAP);
        assert_eq!(found.pins.len(), FOUND_PINS_ROOMS_CAP);
        assert!(
            !found
                .pins
                .contains_key(&("discord:1:0".into(), "d:0".into()))
        );
        assert!(
            !found
                .pins
                .contains_key(&("discord:1:3".into(), "d:3".into()))
        );
        assert!(
            found
                .pins
                .contains_key(&("discord:1:4".into(), "d:4".into()))
        );
        let last = FOUND_PINS_ROOMS_CAP + 3;
        assert!(
            found
                .pins
                .contains_key(&(format!("discord:1:{last}"), format!("d:{last}")))
        );
    }
}
