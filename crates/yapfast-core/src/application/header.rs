//! What a conversation's header opens: its pinned messages, a search of a
//! DM's messages or a whole server's, and the picker that adds friends to a
//! DM.

use super::*;

fn strip_cached_previews(hits: &mut [chat::SearchHit]) {
    for hit in hits {
        for att in &mut hit.message.attachments {
            att.preview = None;
            att.preview_failed = false;
        }
    }
}

fn cache_put_page(
    cache: &mut std::collections::VecDeque<(u32, Vec<chat::SearchHit>)>,
    page: u32,
    mut hits: Vec<chat::SearchHit>,
) {
    if page == 0 || hits.is_empty() {
        return;
    }
    strip_cached_previews(&mut hits);
    if let Some(pos) = cache
        .iter()
        .position(|(cached_page, _)| *cached_page == page)
    {
        cache.remove(pos);
    }
    cache.push_back((page, hits));
    while cache.len() > SEARCH_PAGE_CACHE_CAP {
        cache.pop_front();
    }
}

fn cache_take_page(
    cache: &mut std::collections::VecDeque<(u32, Vec<chat::SearchHit>)>,
    page: u32,
) -> Option<Vec<chat::SearchHit>> {
    let pos = cache
        .iter()
        .position(|(cached_page, _)| *cached_page == page)?;
    cache.remove(pos).map(|(_, hits)| hits)
}

impl Application {
    pub(super) fn show_pins(&mut self, shown: bool) -> Vec<Effect> {
        self.state.pins = None;
        let Some(room) = self
            .state
            .conversation_that(|can| can.pins)
            // A forum's messages are its posts'.
            .filter(|room| shown && !room.forum)
            .map(|room| room.id.clone())
        else {
            return vec![];
        };
        self.state.add_people = None;
        let mut effects = self.close_threads();
        self.state.pins = Some(Pins {
            room: room.clone(),
            messages: None,
        });
        effects.push(Effect::Backend(Command::Discord(DiscordCommand::Pins {
            room,
        })));
        effects
    }

    pub(super) fn pins_came(&mut self, room: String, result: Result<Vec<ChatMessage>, String>) {
        if let Some(pins) = self.state.pins.as_mut().filter(|pins| pins.room == room) {
            pins.messages = Some(result);
        }
    }

    pub(super) fn peek_channel(&mut self, room_id: String) -> Vec<Effect> {
        let Some(room) = self.state.rooms.iter().find(|r| r.id == room_id) else {
            return self.close_peek();
        };
        if room.voice
            || room.forum
            || room.locked
            || self.state.selected.as_deref() == Some(room_id.as_str())
        {
            return self.close_peek();
        }
        let name = room.name.clone();
        // Preview mode or already-open/cached timeline needs zero HTTP calls.
        if self.state.preview {
            let messages: Vec<ChatMessage> = self
                .samples
                .get(&room_id)
                .map(|list| {
                    let start = list.len().saturating_sub(5);
                    list[start..].iter().map(|m| (**m).clone()).collect()
                })
                .unwrap_or_default();
            self.state.peek = Some(PeekPreview {
                room: room_id,
                name,
                loading: false,
                error: None,
                messages,
            });
            return vec![];
        }
        if let Some(shown) = self.shown.iter().find(|s| s.room == room_id) {
            let start = shown.messages.len().saturating_sub(5);
            let messages: Vec<ChatMessage> = shown.messages[start..]
                .iter()
                .map(|m| (**m).clone())
                .collect();
            self.state.peek = Some(PeekPreview {
                room: room_id,
                name,
                loading: false,
                error: None,
                messages,
            });
            return vec![];
        }
        let now = crate::clock::now_ms();
        if let Some(pos) = self.peek_cache.iter().position(|(id, _, _)| id == &room_id) {
            let (_, fetched_at, _) = &self.peek_cache[pos];
            if now.saturating_sub(*fetched_at) < PEEK_CACHE_TTL_MS {
                let entry = self.peek_cache.remove(pos).unwrap();
                let messages = entry.2.clone();
                self.peek_cache.push_back(entry);
                self.state.peek = Some(PeekPreview {
                    room: room_id,
                    name,
                    loading: false,
                    error: None,
                    messages,
                });
                return vec![];
            } else {
                self.peek_cache.remove(pos);
            }
        }
        if self
            .state
            .peek
            .as_ref()
            .is_some_and(|p| p.room == room_id && p.loading)
        {
            return vec![];
        }
        self.peek_request = self.peek_request.wrapping_add(1);
        let request = self.peek_request;
        self.state.peek = Some(PeekPreview {
            room: room_id.clone(),
            name,
            loading: true,
            error: None,
            messages: Vec::new(),
        });
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::PeekHistory {
                room: room_id,
                request,
            },
        ))]
    }

    pub(super) fn close_peek(&mut self) -> Vec<Effect> {
        if self.state.peek.take().is_some() {
            self.peek_request = self.peek_request.wrapping_add(1);
        }
        vec![]
    }

    pub(super) fn peek_history_came(
        &mut self,
        room: String,
        request: u64,
        result: Result<Vec<ChatMessage>, String>,
    ) {
        if self.peek_request != request {
            return;
        }
        let Some(peek) = self.state.peek.as_mut().filter(|p| p.room == room) else {
            return;
        };
        peek.loading = false;
        match result {
            Ok(mut messages) => {
                if messages.len() > 5 {
                    let keep = messages.len() - 5;
                    messages.drain(..keep);
                }
                let now = crate::clock::now_ms();
                if let Some(pos) = self.peek_cache.iter().position(|(id, _, _)| id == &room) {
                    self.peek_cache.remove(pos);
                }
                self.peek_cache.push_back((room, now, messages.clone()));
                while self.peek_cache.len() > PEEK_CACHE_CAP {
                    self.peek_cache.pop_front();
                }
                peek.messages = messages;
                peek.error = None;
            }
            Err(error) => {
                peek.error = Some(error);
            }
        }
    }

    pub(super) fn fetch_stream_preview(
        &mut self,
        room: String,
        user: String,
        version: u64,
    ) -> Vec<Effect> {
        if self.state.preview || Network::of(&room) != Network::Discord {
            self.state.stream_preview = Some(StreamPreview {
                room,
                user,
                loading: false,
                unavailable: true,
                picture: None,
            });
            return vec![];
        }
        self.stream_preview_request = self.stream_preview_request.wrapping_add(1);
        let request = self.stream_preview_request;
        // Keep the existing frame while refreshing the same stream every ~10 s so it never flickers.
        let same_stream = self
            .state
            .stream_preview
            .as_ref()
            .filter(|existing| existing.room == room && existing.user == user);
        let keep_picture = same_stream.and_then(|existing| existing.picture.clone());
        let loading = keep_picture.is_none();
        self.state.stream_preview = Some(StreamPreview {
            room: room.clone(),
            user: user.clone(),
            loading,
            unavailable: false,
            picture: keep_picture,
        });
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::StreamPreview {
                room,
                user,
                request,
                version,
            },
        ))]
    }

    pub(super) fn clear_stream_preview(&mut self) -> Vec<Effect> {
        let had = self.state.stream_preview.take().is_some();
        self.stream_preview_request = self.stream_preview_request.wrapping_add(1);
        if had && !self.state.preview {
            vec![Effect::Backend(Command::Discord(
                DiscordCommand::CancelStreamPreview,
            ))]
        } else {
            vec![]
        }
    }

    pub(super) fn stream_preview_came(
        &mut self,
        room: String,
        user: String,
        request: u64,
        picture: Option<Arc<Picture>>,
        unavailable: bool,
    ) {
        if self.stream_preview_request != request {
            return;
        }
        let Some(preview) = self
            .state
            .stream_preview
            .as_mut()
            .filter(|existing| existing.room == room && existing.user == user)
        else {
            return;
        };
        preview.loading = false;
        if let Some(picture) = picture {
            preview.picture = Some(picture);
            preview.unavailable = false;
        } else {
            preview.unavailable = unavailable || preview.picture.is_none();
        }
    }

    pub(super) fn search(
        &mut self,
        query: String,
        bindings: Vec<chat::SearchUserBinding>,
    ) -> Vec<Effect> {
        let query = query.trim().to_owned();
        let (Some(place), false) = (self.state.search_place(), query.is_empty()) else {
            return self.close_search();
        };
        let place_label = self.state.search_place_label(&place);
        self.state.edit_history = None;
        self.search_request = self.search_request.wrapping_add(1);
        let generation = self.search_request;
        self.state.search = Some(Search {
            place: place.clone(),
            place_label,
            query: query.clone(),
            bindings: bindings.clone(),
            generation,
            active_request: generation,
            page: 1,
            requested_page: 1,
            loading: true,
            ..Search::default()
        });
        vec![Effect::Backend(Command::Discord(DiscordCommand::Search {
            place,
            query,
            bindings,
            generation,
            request: generation,
            offset: 0,
        }))]
    }

    pub(super) fn search_here(&mut self) -> Vec<Effect> {
        let Some(search) = self.state.search.as_ref() else {
            return vec![];
        };
        if self.state.search_place().is_none() {
            return vec![];
        }
        let query = search.query.clone();
        let bindings = search.bindings.clone();
        self.search(query, bindings)
    }

    pub(super) fn close_search(&mut self) -> Vec<Effect> {
        let had = self.state.search.take().is_some();
        self.search_request = self.search_request.wrapping_add(1);
        self.trim_offscreen_pictures(false);
        if had {
            vec![Effect::Backend(Command::Discord(
                DiscordCommand::ClearSearch,
            ))]
        } else {
            vec![]
        }
    }

    pub(super) fn search_viewport(&mut self, start: usize, end: usize) -> Vec<Effect> {
        let Some(search) = self.state.search.as_mut() else {
            return vec![];
        };
        if search.results.is_empty() {
            return vec![];
        }
        let keep_start = start.saturating_sub(12);
        let keep_end = end.saturating_add(12).min(search.results.len());
        for (idx, hit) in search.results.iter_mut().enumerate() {
            if idx < keep_start || idx >= keep_end {
                let mut cleared = false;
                for att in &mut hit.message.attachments {
                    if att.preview.take().is_some() {
                        att.preview_failed = false;
                        cleared = true;
                    }
                }
                if cleared {
                    search.preview_requested.remove(&hit.message.item);
                }
            }
        }
        let req_start = start.saturating_sub(2);
        let req_end = end.saturating_add(4).min(search.results.len());
        let mut items = Vec::new();
        for hit in &search.results[req_start..req_end] {
            if search.preview_requested.contains(&hit.message.item) {
                continue;
            }
            let needs_preview = hit
                .message
                .attachments
                .iter()
                .any(|a| (a.image || a.video) && a.preview.is_none() && !a.preview_failed);
            if needs_preview {
                search.preview_requested.insert(hit.message.item.clone());
                items.push((hit.room.clone(), hit.message.item.clone()));
            }
        }
        if items.is_empty() {
            vec![]
        } else {
            vec![Effect::Backend(Command::Discord(
                DiscordCommand::SearchPreviews {
                    request: search.generation,
                    items,
                },
            ))]
        }
    }

    pub(super) fn search_preview(
        &mut self,
        request: u64,
        item: String,
        index: usize,
        preview: Option<Arc<Picture>>,
    ) {
        let Some(search) = self
            .state
            .search
            .as_mut()
            .filter(|search| search.generation == request)
        else {
            return;
        };
        if let Some(hit) = search
            .results
            .iter_mut()
            .find(|hit| hit.message.item == item)
            && let Some(attachment) = hit.message.attachments.get_mut(index)
        {
            match preview {
                Some(picture) => {
                    attachment.preview = Some(picture);
                    attachment.preview_failed = false;
                }
                None => {
                    attachment.preview_failed = true;
                }
            }
        }
    }

    /// Navigates directly to 1-based `target_page` using either the bounded LRU
    /// page cache (zero HTTP requests) or a single HTTP request with
    /// `offset = (target_page - 1) * SEARCH_PAGE`.
    pub(super) fn search_page(&mut self, target_page: u32) -> Vec<Effect> {
        self.search_page_with_highlight(target_page, None)
    }

    fn search_page_with_highlight(
        &mut self,
        target_page: u32,
        highlight_index: Option<usize>,
    ) -> Vec<Effect> {
        let Some(search) = self.state.search.as_mut() else {
            return vec![];
        };
        let max_page = search.total_pages();
        if max_page == 0 || target_page == 0 || target_page > max_page {
            return vec![];
        }
        search.jump_hint = SearchHint::None;
        search.error = None;
        if !search.loading && search.page == target_page {
            search.pending_highlight = None;
            search.highlight_index = highlight_index.filter(|&row| row < search.results.len());
            if highlight_index.is_some() {
                search.page_revision = search.page_revision.wrapping_add(1);
            }
            return vec![];
        }
        if search.loading && search.requested_page == target_page {
            search.pending_highlight =
                highlight_index.map(|row| (search.active_request, target_page, row));
            return vec![];
        }
        if let Some(mut cached) = cache_take_page(&mut search.page_cache, target_page) {
            cached.truncate(SEARCH_PAGE as usize);
            let old_page = search.page;
            let old_hits = std::mem::take(&mut search.results);
            cache_put_page(&mut search.page_cache, old_page, old_hits);
            // Supersede any in-flight page request so its late response is ignored.
            self.search_request = self.search_request.wrapping_add(1);
            search.active_request = self.search_request;
            search.results = cached;
            search.page = target_page;
            search.requested_page = target_page;
            search.loading = false;
            search.pending_highlight = None;
            search.highlight_index = highlight_index.filter(|&row| row < search.results.len());
            search.preview_requested.clear();
            search.page_revision = search.page_revision.wrapping_add(1);
            self.trim_offscreen_pictures(false);
            return vec![];
        }
        self.search_request = self.search_request.wrapping_add(1);
        let request = self.search_request;
        search.active_request = request;
        search.requested_page = target_page;
        search.loading = true;
        // Defer highlight until the matching response succeeds so fetch errors preserve prior selection.
        search.pending_highlight = highlight_index.map(|row| (request, target_page, row));
        let offset = search.expected_offset();
        vec![Effect::Backend(Command::Discord(DiscordCommand::Search {
            place: search.place.clone(),
            query: search.query.clone(),
            bindings: search.bindings.clone(),
            generation: search.generation,
            request,
            offset,
        }))]
    }

    /// Jumps directly to 1-based result `#N` (e.g. `42` or `#42`), fetching the
    /// owning page and highlighting row `(N - 1) % SEARCH_PAGE`.
    pub(super) fn search_jump_result(&mut self, position: String) -> Vec<Effect> {
        let Some(search) = self.state.search.as_mut() else {
            return vec![];
        };
        search.jump_revision = search.jump_revision.wrapping_add(1);
        let max_results = search
            .total
            .min(SEARCH_MAX_PAGES.saturating_mul(SEARCH_PAGE));
        if max_results == 0 {
            search.jump_hint = SearchHint::None;
            return vec![];
        }
        let trimmed = position.trim().trim_start_matches('#').trim();
        let parsed = (!trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()))
            .then(|| trimmed.parse::<u32>().ok())
            .flatten();
        match parsed {
            Some(n) if n >= 1 && n <= max_results => {
                search.jump_hint = SearchHint::None;
                let target_page = (n - 1) / SEARCH_PAGE + 1;
                let row_index = ((n - 1) % SEARCH_PAGE) as usize;
                self.search_page_with_highlight(target_page, Some(row_index))
            }
            Some(n) if n > max_results && search.total > max_results => {
                search.jump_hint = SearchHint::ResultCap { cap: max_results };
                vec![]
            }
            _ => {
                search.jump_hint = SearchHint::ResultRange { max: max_results };
                vec![]
            }
        }
    }

    pub(super) fn search_start_at(&mut self, position: String) -> Vec<Effect> {
        let trimmed = position.trim();
        if trimmed.starts_with('#') {
            return self.search_jump_result(position);
        }
        let Some(search) = self.state.search.as_mut() else {
            return vec![];
        };
        search.jump_revision = search.jump_revision.wrapping_add(1);
        let max_page = search.total_pages();
        if max_page == 0 {
            search.jump_hint = SearchHint::None;
            return vec![];
        }
        let parsed = (!trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| trimmed.parse::<u32>().ok())
            .flatten();
        match parsed {
            Some(page) if page >= 1 && page <= max_page => {
                search.jump_hint = SearchHint::None;
                self.search_page(page)
            }
            Some(page) if page > max_page && search.raw_total_pages() > SEARCH_MAX_PAGES => {
                search.jump_hint = SearchHint::PageCap {
                    cap: SEARCH_MAX_PAGES,
                };
                vec![]
            }
            _ => {
                search.jump_hint = SearchHint::PageRange { max: max_page };
                vec![]
            }
        }
    }

    pub(super) fn more_results(&mut self) -> Vec<Effect> {
        let Some(next_page) = self
            .state
            .search
            .as_ref()
            .filter(|search| !search.loading && search.has_next())
            .map(|search| search.page.saturating_add(1))
        else {
            return vec![];
        };
        self.search_page(next_page)
    }

    /// Takes a page of results for the search on screen, if it matches both
    /// the active request id and the expected offset.
    pub(super) fn found(
        &mut self,
        request: u64,
        offset: u32,
        result: Result<(u32, Vec<chat::SearchHit>), String>,
    ) -> Vec<Effect> {
        let Some(search) = self.state.search.as_mut().filter(|search| {
            search.loading
                && self.search_request == request
                && search.active_request == request
                && search.expected_offset() == offset
        }) else {
            return vec![];
        };
        search.loading = false;
        match result {
            Ok((total, mut page)) => {
                page.truncate(SEARCH_PAGE as usize);
                if search.page != search.requested_page && !search.results.is_empty() {
                    let old_page = search.page;
                    let old_hits = std::mem::take(&mut search.results);
                    cache_put_page(&mut search.page_cache, old_page, old_hits);
                }
                if let Some(pos) = search
                    .page_cache
                    .iter()
                    .position(|(cached_page, _)| *cached_page == search.requested_page)
                {
                    search.page_cache.remove(pos);
                }
                search.results = page;
                search.total = total;
                search.page = search.requested_page;
                search.error = None;
                search.jump_hint = SearchHint::None;
                search.highlight_index = match search.pending_highlight.take() {
                    Some((req, page_num, row))
                        if req == request
                            && page_num == search.page
                            && row < search.results.len() =>
                    {
                        Some(row)
                    }
                    _ => None,
                };
                search.preview_requested.clear();
                search.page_revision = search.page_revision.wrapping_add(1);
                self.trim_offscreen_pictures(false);
            }
            Err(error) => {
                // Keep current page results, selection, highlight & cache intact on rate limit or network error.
                search.pending_highlight = None;
                search.requested_page = search.page;
                search.error = Some(error);
            }
        }
        vec![]
    }

    pub(super) fn open_add_people(&mut self) -> Vec<Effect> {
        let room = self
            .state
            .dm_that(|can| can.group_dms)
            .filter(|_| self.state.discord_online)
            .map(|room| room.id.clone());
        if let Some(room) = room {
            self.state.pins = None;
            self.state.add_people = Some(AddPeople {
                room,
                ..AddPeople::default()
            });
        }
        vec![]
    }

    pub(super) fn choose_person(&mut self, user: String) -> Vec<Effect> {
        let room = self.state.group_room();
        let Some(picker) = self
            .state
            .add_people
            .as_mut()
            .filter(|picker| !picker.adding)
        else {
            return vec![];
        };
        if let Some(index) = picker.chosen.iter().position(|chosen| chosen == &user) {
            picker.chosen.remove(index);
        } else if picker.chosen.len() < room {
            picker.chosen.push(user);
        }
        picker.error = None;
        vec![]
    }

    /// Adds those chosen to the group DM, or with a one-to-one DM, makes a
    /// group of them and its other person, as Discord's client does; the
    /// DM itself stays as it was.
    pub(super) fn add_people(&mut self) -> Vec<Effect> {
        let person = self.state.one_to_one().and_then(|room| room.person.clone());
        let Some(picker) = self
            .state
            .add_people
            .as_mut()
            .filter(|picker| !picker.adding && !picker.chosen.is_empty())
        else {
            return vec![];
        };
        picker.adding = true;
        picker.error = None;
        let command = match person {
            Some(person) => DiscordCommand::AddToGroup {
                room: None,
                users: std::iter::once(person)
                    .chain(picker.chosen.iter().cloned())
                    .collect(),
            },
            None => DiscordCommand::AddToGroup {
                room: Some(picker.room.clone()),
                users: picker.chosen.clone(),
            },
        };
        vec![Effect::Backend(Command::Discord(command))]
    }

    /// A group made opens once the DM list has it.
    pub(super) fn group_changed(&mut self, result: Result<String, String>) {
        match result {
            Ok(room) => {
                if self.state.add_people.take().is_some()
                    && self.state.selected.as_ref() != Some(&room)
                {
                    self.pending_open = Some(room);
                }
            }
            Err(error) => match &mut self.state.add_people {
                Some(picker) => {
                    picker.adding = false;
                    picker.error = Some(error);
                }
                None => self.state.notice = Some(error),
            },
        }
    }
}

#[cfg(test)]
mod stage5_search_tests {
    use super::*;

    fn hit(id: u32) -> chat::SearchHit {
        chat::SearchHit {
            room: "discord:1:2".into(),
            message: ChatMessage {
                id: format!("d:{id}"),
                item: format!("d:{id}"),
                author: "Alice".into(),
                body: format!("hit {id}"),
                ..Default::default()
            },
        }
    }

    #[test]
    fn search_jump_defers_highlight_until_matching_page_and_preserves_state_on_error() {
        let mut app = Application::default();
        app.state.search = Some(Search {
            place: "discord:1:2".into(),
            query: "hello".into(),
            generation: 1,
            active_request: 1,
            total: 100,
            results: (0..25).map(hit).collect(),
            page: 1,
            requested_page: 1,
            highlight_index: Some(3),
            ..Default::default()
        });

        // Jump to #30 (page 2, row 4): must NOT overwrite current page 1 highlight before fetch arrives!
        let eff = app.dispatch(Action::SearchStartAt("#30".into()));
        let req2 = match eff.as_slice() {
            [
                Effect::Backend(Command::Discord(DiscordCommand::Search {
                    request,
                    offset: 25,
                    ..
                })),
            ] => *request,
            other => panic!("expected page 2 fetch, got {}", other.len()),
        };
        assert_eq!(app.state.search.as_ref().unwrap().highlight_index, Some(3));
        assert_eq!(
            app.state.search.as_ref().unwrap().pending_highlight,
            Some((req2, 2, 4))
        );

        // Fetch fails (e.g. 429): pending cleared, prior page 1 results + highlight 3 preserved!
        app.apply(Event::Found {
            request: req2,
            offset: 25,
            result: Err("Rate limited".into()),
        });
        let s = app.state.search.as_ref().unwrap();
        assert_eq!(s.page, 1);
        assert_eq!(s.highlight_index, Some(3));
        assert!(s.pending_highlight.is_none());

        // Retry #30 and succeed -> page 2 loaded with highlight_index = Some(4).
        let eff = app.dispatch(Action::SearchStartAt("#30".into()));
        let req3 = match eff.as_slice() {
            [Effect::Backend(Command::Discord(DiscordCommand::Search { request, .. }))] => *request,
            _ => panic!("expected retry fetch"),
        };
        app.apply(Event::Found {
            request: req3,
            offset: 25,
            result: Ok((100, (25..50).map(hit).collect())),
        });
        let s = app.state.search.as_ref().unwrap();
        assert_eq!(s.page, 2);
        assert_eq!(s.highlight_index, Some(4));
        assert!(s.pending_highlight.is_none());

        // Jump to cached page 1 result #1 -> applies highlight immediately with zero HTTP!
        assert!(app.dispatch(Action::SearchStartAt("#1".into())).is_empty());
        let s = app.state.search.as_ref().unwrap();
        assert_eq!(s.page, 1);
        assert_eq!(s.highlight_index, Some(0));

        // Out-of-range #999 produces typed ResultRange hint localized in both EN and RU.
        assert!(
            app.dispatch(Action::SearchStartAt("#999".into()))
                .is_empty()
        );
        let s = app.state.search.as_ref().unwrap();
        assert_eq!(s.jump_hint, SearchHint::ResultRange { max: 100 });
        assert!(s.jump_hint.localized(false).contains("1 to 100"));
        assert!(s.jump_hint.localized(true).contains("от 1 до 100"));
    }
}
