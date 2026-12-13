//! Message translation actions, bounded cache lookups, and channel auto-translate.

use super::*;
use crate::translate::{
    MAX_AUTO_TRANSLATE_BURST, MAX_IN_FLIGHT, MAX_TRACKED_MESSAGES, MessageTranslation,
    TranslationStatus, effective_target_lang, normalize_target_code, truncate_text,
};

const MAX_AUTO_SEEN: usize = 512;
/// Bounded working set of queued auto-translate items waiting for an in-flight slot.
const MAX_PENDING_AUTO_TRANSLATE: usize = 24;

pub(super) struct PendingTranslation {
    pub(super) room: String,
    pub(super) item: String,
    pub(super) target_lang: String,
    pub(super) source_text: String,
    pub(super) auto: bool,
    pub(super) session: u64,
    pub(super) account: Option<String>,
    pub(super) cancel: tokio::sync::watch::Sender<()>,
}

impl Application {
    pub(super) fn set_translation_consent(&mut self, granted: bool) {
        self.translation_owner = if granted && !self.state.switching_account {
            self.state
                .discord_user
                .clone()
                .map(|user| (user, self.discord_generation()))
        } else {
            None
        };
        if self.translation_owner.is_none() {
            self.state.auto_translate_rooms.clear();
            self.translate_pending.clear();
            self.auto_translated_items.clear();
            self.prune_translations();
        }
    }

    fn auto_allowed(&self, room: &str) -> bool {
        !self.state.switching_account
            && Network::of(room) == Network::Discord
            && self
                .translation_owner
                .as_ref()
                .is_some_and(|(id, generation)| {
                    Some(id) == self.state.discord_user.as_ref()
                        && *generation == self.discord_generation()
                })
    }

    fn translation_current(&self, p: &PendingTranslation) -> bool {
        self.state.translator_plugin
            && !self.state.switching_account
            && p.session == self.discord_generation()
            && p.account == self.state.discord_user
            && (!p.auto
                || (self.auto_allowed(&p.room)
                    && self.state.auto_translate_rooms.contains(&p.room)))
            && self.state.room_of(&p.item) == Some(&p.room)
            && self
                .state
                .message(&p.item)
                .is_some_and(|m| !m.deleted && truncate_text(m.body.trim()) == p.source_text)
            && p.target_lang
                == effective_target_lang(
                    &self.state.translate_target_lang,
                    crate::clock::language() == crate::clock::Language::Russian,
                )
    }

    /// Dropping a request closes the worker's receiver, including before its first poll.
    pub fn translation_permit(&self, request: u64) -> Option<tokio::sync::watch::Receiver<()>> {
        let pending = self.translate_in_flight.get(&request)?;
        self.translation_current(pending)
            .then(|| pending.cancel.subscribe())
    }

    fn discard_request(&mut self, request: u64) {
        if let Some(p) = self.translate_in_flight.remove(&request) {
            self.auto_translated_items.remove(&p.item);
            if self
                .state
                .translations
                .get(&p.item)
                .is_some_and(|v| matches!(v.status, TranslationStatus::Loading))
            {
                self.state.translations.remove(&p.item);
                self.translate_order.retain(|item| item != &p.item);
                self.state.translations_version = self.state.translations_version.wrapping_add(1);
            }
        }
    }

    pub(super) fn prune_translations(&mut self) {
        if let Some((id, generation)) = &self.translation_owner
            && (Some(id) != self.state.discord_user.as_ref()
                || *generation != self.discord_generation())
        {
            self.translation_owner = None;
            self.state.auto_translate_rooms.clear();
            self.clear_translations();
        }
        while let Some(req) = self
            .translate_in_flight
            .iter()
            .find_map(|(id, p)| (!self.translation_current(p)).then_some(*id))
        {
            self.discard_request(req);
        }
        let state = &self.state;
        self.translate_pending.retain(|(room, _, _)| {
            !state.switching_account
                && state.auto_translate_rooms.contains(room)
                && (state.selected.as_ref() == Some(room)
                    || state.aside.as_ref().is_some_and(|a| &a.room == room))
        });
    }

    pub(super) fn set_translator_plugin(&mut self, enabled: bool) {
        self.state.translator_plugin = enabled;
        if !enabled {
            self.clear_translations();
        }
    }

    pub(super) fn translate_message(
        &mut self,
        item: String,
        explicit_room: Option<String>,
        explicit_text: Option<String>,
        auto: bool,
    ) -> Vec<Effect> {
        if !self.state.translator_plugin {
            return vec![];
        }
        let Some(room) = explicit_room.or_else(|| self.state.room_of(&item).cloned()) else {
            return vec![];
        };
        if auto && (!self.auto_allowed(&room) || !self.state.auto_translate_rooms.contains(&room)) {
            return vec![];
        }
        self.prune_translations();
        if self.state.switching_account {
            return vec![];
        }
        let Some(raw_body) = explicit_text.or_else(|| {
            self.state
                .message(&item)
                .filter(|msg| !msg.deleted)
                .map(|msg| msg.body.clone())
        }) else {
            return vec![];
        };
        let trimmed = raw_body.trim();
        if trimmed.is_empty() {
            return vec![];
        }
        let source = truncate_text(trimmed);
        let ui_ru = crate::clock::language() == crate::clock::Language::Russian;
        let target = effective_target_lang(&self.state.translate_target_lang, ui_ru);

        if let Some(existing) = self.state.translations.get_mut(&item) {
            match &existing.status {
                TranslationStatus::Ready { target_lang, .. }
                    if target_lang == target && existing.source_text == source =>
                {
                    if !existing.visible {
                        existing.visible = true;
                        self.state.translations_version =
                            self.state.translations_version.wrapping_add(1);
                    }
                    return vec![];
                }
                TranslationStatus::Loading if existing.source_text == source => {
                    if !existing.visible {
                        existing.visible = true;
                        self.state.translations_version =
                            self.state.translations_version.wrapping_add(1);
                    }
                    return vec![];
                }
                _ => {}
            }
        }

        if let Some(cached) = self.translate_cache.get(target, source) {
            self.record_translation(
                item,
                MessageTranslation {
                    room,
                    status: TranslationStatus::Ready {
                        text: cached.text,
                        source_lang: cached.source_lang,
                        target_lang: target.to_owned(),
                    },
                    visible: true,
                    source_text: source.to_owned(),
                },
            );
            return vec![];
        }

        if self.translate_in_flight.len() >= MAX_IN_FLIGHT {
            if auto {
                if self.translate_pending.len() < MAX_PENDING_AUTO_TRANSLATE
                    && !self
                        .translate_pending
                        .iter()
                        .any(|(_, queued_item, _)| queued_item == &item)
                {
                    self.translate_pending
                        .push_back((room, item, source.to_owned()));
                }
            } else {
                self.state.notice = Some(
                    crate::clock::tr(
                        "Too many translations in progress. Try again in a moment.",
                        "Слишком много активных переводов. Попробуйте через секунду.",
                    )
                    .into(),
                );
            }
            return vec![];
        }

        self.translate_request = self.translate_request.wrapping_add(1);
        let request_id = self.translate_request;
        self.translate_in_flight.insert(
            request_id,
            PendingTranslation {
                auto,
                session: self.discord_generation(),
                account: self.state.discord_user.clone(),
                cancel: tokio::sync::watch::channel(()).0,
                room: room.clone(),
                item: item.clone(),
                target_lang: target.to_owned(),
                source_text: source.to_owned(),
            },
        );
        self.record_translation(
            item.clone(),
            MessageTranslation {
                room: room.clone(),
                status: TranslationStatus::Loading,
                visible: true,
                source_text: source.to_owned(),
            },
        );
        vec![Effect::TranslateMessage {
            request_id,
            room,
            item,
            text: source.to_owned(),
            target_lang: target.to_owned(),
        }]
    }

    pub(super) fn hide_translation(&mut self, item: &str) {
        let remove = self
            .state
            .translations
            .get(item)
            .is_some_and(|entry| matches!(entry.status, TranslationStatus::Error(_)));
        if remove {
            self.state.translations.remove(item);
            self.translate_order.retain(|id| id != item);
            self.state.translations_version = self.state.translations_version.wrapping_add(1);
        } else if let Some(entry) = self.state.translations.get_mut(item)
            && entry.visible
        {
            entry.visible = false;
            self.state.translations_version = self.state.translations_version.wrapping_add(1);
        }
    }

    pub(super) fn set_translate_target_lang(&mut self, code: String) {
        let next = normalize_target_code(&code).to_owned();
        if self.state.translate_target_lang != next {
            self.state.translate_target_lang = next;
            self.prune_translations();
            self.translate_pending.clear();
            self.auto_translated_items.clear();
        }
    }

    pub(super) fn set_auto_translate_rooms(&mut self, rooms: HashSet<String>) {
        self.state.auto_translate_rooms = rooms
            .into_iter()
            .filter(|room| self.auto_allowed(room))
            .collect();
        self.translate_pending
            .retain(|(room, _, _)| self.state.auto_translate_rooms.contains(room));
    }

    pub(super) fn toggle_auto_translate_room(&mut self, room: String) -> Vec<Effect> {
        if !self.state.translator_plugin {
            return vec![];
        }
        if !self.auto_allowed(&room) {
            return vec![];
        }
        if self.state.auto_translate_rooms.remove(&room) {
            self.translate_pending.retain(|(r, _, _)| r != &room);
            self.prune_translations();
            return vec![];
        }
        self.state.auto_translate_rooms.insert(room.clone());
        self.auto_translate_room_messages(&room, false)
    }

    pub(super) fn auto_translate_timeline(&mut self, room: &str) -> Vec<Effect> {
        self.prune_translations();
        if !self.state.translator_plugin
            || !self.auto_allowed(room)
            || !self.state.auto_translate_rooms.contains(room)
        {
            return vec![];
        }
        let mut effects = self.drain_pending_translations();
        effects.extend(self.auto_translate_room_messages(room, true));
        effects
    }

    fn auto_translate_room_messages(&mut self, room: &str, skip_own: bool) -> Vec<Effect> {
        let candidates: Vec<(String, String)> = if self.state.selected.as_deref() == Some(room) {
            self.state
                .messages
                .iter()
                .rev()
                .filter(|msg| {
                    !msg.deleted
                        && (!skip_own || !msg.own)
                        && !msg.body.trim().is_empty()
                        && !self.auto_translated_items.contains(&msg.item)
                        && !self.state.translations.contains_key(&msg.item)
                })
                .take(MAX_AUTO_TRANSLATE_BURST)
                .map(|msg| (msg.item.clone(), msg.body.clone()))
                .collect()
        } else if let Some(aside) = self.state.aside.as_ref().filter(|a| a.room == room) {
            aside
                .messages
                .iter()
                .rev()
                .filter(|msg| {
                    !msg.deleted
                        && (!skip_own || !msg.own)
                        && !msg.body.trim().is_empty()
                        && !self.auto_translated_items.contains(&msg.item)
                        && !self.state.translations.contains_key(&msg.item)
                })
                .take(MAX_AUTO_TRANSLATE_BURST)
                .map(|msg| (msg.item.clone(), msg.body.clone()))
                .collect()
        } else {
            return vec![];
        };

        let mut effects = Vec::new();
        for (item, body) in candidates.into_iter().rev() {
            if self.auto_translated_items.len() >= MAX_AUTO_SEEN {
                self.auto_translated_items.clear();
            }
            let emitted =
                self.translate_message(item.clone(), Some(room.to_owned()), Some(body), true);
            if !emitted.is_empty() || self.state.translations.contains_key(&item) {
                self.auto_translated_items.insert(item);
            }
            effects.extend(emitted);
        }
        effects
    }

    pub(super) fn translation_ready(
        &mut self,
        request_id: u64,
        room: String,
        item: String,
        target_lang: String,
        result: Result<(String, Option<String>), String>,
    ) -> Vec<Effect> {
        self.prune_translations();
        let Some(pending) = self.translate_in_flight.remove(&request_id) else {
            return vec![];
        };
        if !self.state.translator_plugin
            || pending.room != room
            || pending.item != item
            || pending.target_lang != target_lang
        {
            return self.drain_pending_translations();
        }
        // Ignore stale completions for deleted messages or rooms no longer visible.
        let still_live = self.state.message(&item).is_some_and(|msg| !msg.deleted)
            && (self.state.selected.as_deref() == Some(room.as_str())
                || self
                    .state
                    .aside
                    .as_ref()
                    .is_some_and(|aside| aside.room == room));
        if !still_live {
            return self.drain_pending_translations();
        }
        let source_text = pending.source_text;
        match result {
            Ok((translated, source_lang)) => {
                self.translate_cache.insert(
                    target_lang.clone(),
                    source_text.clone(),
                    translated.clone(),
                    source_lang.clone(),
                );
                self.record_translation(
                    item,
                    MessageTranslation {
                        room,
                        status: TranslationStatus::Ready {
                            text: translated,
                            source_lang,
                            target_lang,
                        },
                        visible: true,
                        source_text,
                    },
                );
            }
            Err(error) => {
                self.record_translation(
                    item,
                    MessageTranslation {
                        room,
                        status: TranslationStatus::Error(error),
                        visible: true,
                        source_text,
                    },
                );
            }
        }
        self.drain_pending_translations()
    }

    /// Drains queued items from the bounded auto-translate working set as in-flight
    /// slots become available, without scanning older channel history.
    fn drain_pending_translations(&mut self) -> Vec<Effect> {
        if !self.state.translator_plugin {
            self.translate_pending.clear();
            return vec![];
        }
        let mut effects = Vec::new();
        while self.translate_in_flight.len() < MAX_IN_FLIGHT {
            let Some((room, item, body)) = self.translate_pending.pop_front() else {
                break;
            };
            let room_visible = self.state.selected.as_deref() == Some(room.as_str())
                || self
                    .state
                    .aside
                    .as_ref()
                    .is_some_and(|aside| aside.room == room);
            if !room_visible || !self.state.auto_translate_rooms.contains(&room) {
                continue;
            }
            if self.state.room_of(&item) != Some(&room)
                || self
                    .state
                    .message(&item)
                    .is_none_or(|msg| msg.deleted || truncate_text(msg.body.trim()) != body)
            {
                continue;
            }
            let emitted = self.translate_message(item.clone(), Some(room), Some(body), true);
            if !emitted.is_empty() || self.state.translations.contains_key(&item) {
                self.auto_translated_items.insert(item);
            }
            effects.extend(emitted);
        }
        effects
    }

    pub(super) fn clear_translations(&mut self) {
        let had_visible = !self.state.translations.is_empty();
        self.state.translations.clear();
        self.translate_order.clear();
        self.translate_in_flight.clear();
        self.translate_pending.clear();
        self.translate_cache.clear();
        self.auto_translated_items.clear();
        if had_visible {
            self.state.translations_version = self.state.translations_version.wrapping_add(1);
        }
    }

    fn record_translation(&mut self, item: String, entry: MessageTranslation) {
        if self.state.translations.contains_key(&item) {
            self.translate_order.retain(|id| id != &item);
        }
        self.state.translations.insert(item.clone(), entry);
        self.translate_order.push_back(item);
        while self.state.translations.len() > MAX_TRACKED_MESSAGES {
            let Some(oldest) = self.translate_order.pop_front() else {
                break;
            };
            self.state.translations.remove(&oldest);
        }
        self.state.translations_version = self.state.translations_version.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::ChatMessage;

    fn test_app_with_message() -> Application {
        let mut app = Application::default();
        app.state
            .rooms
            .push(Arc::new(crate::application::preview::preview_room(
                "discord:1:2",
                "general",
                false,
                3,
            )));
        app.state.selected = Some("discord:1:2".into());
        app.state.messages = Arc::new(vec![Arc::new(ChatMessage {
            id: "d:100".into(),
            item: "d:100".into(),
            author: "Alice".into(),
            body: "Hello world".into(),
            ..Default::default()
        })]);
        app.state.translator_plugin = true;
        app.state.translate_target_lang = "ru".into();
        app.state.discord_user = Some("42".into());
        app.dispatch(Action::SetAutoTranslationConsent(true));
        app
    }

    #[test]
    fn translate_dispatches_effect_caches_result_and_toggles_visibility() {
        let mut app = test_app_with_message();

        // First request emits Effect::TranslateMessage and marks Loading.
        let effects = app.dispatch(Action::TranslateMessage("d:100".into()));
        assert_eq!(effects.len(), 1);
        let request_id = match &effects[0] {
            Effect::TranslateMessage {
                request_id,
                room,
                item,
                text,
                target_lang,
            } => {
                assert_eq!(room, "discord:1:2");
                assert_eq!(item, "d:100");
                assert_eq!(text, "Hello world");
                assert_eq!(target_lang, "ru");
                *request_id
            }
            _ => panic!("expected Effect::TranslateMessage"),
        };
        assert!(matches!(
            app.state.translations.get("d:100").map(|t| &t.status),
            Some(TranslationStatus::Loading)
        ));

        // Duplicate while in flight does not emit a second request.
        assert!(
            app.dispatch(Action::TranslateMessage("d:100".into()))
                .is_empty()
        );

        // Provider completes.
        app.dispatch(Action::TranslationReady {
            request_id,
            room: "discord:1:2".into(),
            item: "d:100".into(),
            target_lang: "ru".into(),
            result: Ok(("Привет мир".into(), Some("en".into()))),
        });
        let entry = app.state.translations.get("d:100").unwrap();
        assert!(entry.visible);
        assert_eq!(
            entry.status,
            TranslationStatus::Ready {
                text: "Привет мир".into(),
                source_lang: Some("en".into()),
                target_lang: "ru".into(),
            }
        );

        // Hide sets visible = false without evicting cache.
        app.dispatch(Action::HideTranslation("d:100".into()));
        assert!(!app.state.translations.get("d:100").unwrap().visible);

        // Re-translating reuses cached result with ZERO HTTP effects.
        assert!(
            app.dispatch(Action::TranslateMessage("d:100".into()))
                .is_empty()
        );
        assert!(app.state.translations.get("d:100").unwrap().visible);
    }

    #[test]
    fn translate_error_shows_safe_message_and_can_be_dismissed() {
        let mut app = test_app_with_message();
        let effects = app.dispatch(Action::TranslateMessage("d:100".into()));
        let Effect::TranslateMessage { request_id, .. } = &effects[0] else {
            panic!("expected Effect::TranslateMessage");
        };
        app.dispatch(Action::TranslationReady {
            request_id: *request_id,
            room: "discord:1:2".into(),
            item: "d:100".into(),
            target_lang: "ru".into(),
            result: Err("Translation timed out.".into()),
        });
        assert!(matches!(
            app.state.translations.get("d:100").map(|t| &t.status),
            Some(TranslationStatus::Error(msg)) if msg == "Translation timed out."
        ));
        app.dispatch(Action::HideTranslation("d:100".into()));
        assert!(!app.state.translations.contains_key("d:100"));
    }

    #[test]
    fn channel_auto_translate_translates_burst_and_caps_in_flight() {
        let mut app = test_app_with_message();
        let mut msgs = Vec::new();
        for i in 0..8 {
            msgs.push(Arc::new(ChatMessage {
                id: format!("d:{i}"),
                item: format!("d:{i}"),
                author: "Bob".into(),
                body: format!("Unique message {i}"),
                ..Default::default()
            }));
        }
        app.state.messages = Arc::new(msgs);
        let effects = app.dispatch(Action::ToggleAutoTranslateRoom("discord:1:2".into()));
        assert!(app.state.auto_translate_rooms.contains("discord:1:2"));
        assert_eq!(effects.len(), MAX_IN_FLIGHT);
    }

    #[test]
    fn translator_plugin_off_blocks_translation_and_clears_active_state() {
        let mut app = test_app_with_message();
        app.state.translator_plugin = false;
        assert!(
            app.dispatch(Action::TranslateMessage("d:100".into()))
                .is_empty()
        );
        assert!(
            app.dispatch(Action::ToggleAutoTranslateRoom("discord:1:2".into()))
                .is_empty()
        );
        assert!(app.state.translations.is_empty());

        app.dispatch(Action::SetTranslatorPlugin(true));
        let effects = app.dispatch(Action::TranslateMessage("d:100".into()));
        assert_eq!(effects.len(), 1);
        assert!(app.state.translations.contains_key("d:100"));

        // Turning plugin OFF clears inline translations immediately.
        app.dispatch(Action::SetTranslatorPlugin(false));
        assert!(app.state.translations.is_empty());
    }

    #[test]
    fn auto_translate_bounded_queue_drains_remaining_items_and_cancels_on_lang_or_delete() {
        let mut app = test_app_with_message();
        app.state.translator_plugin = true;
        let mut msgs = Vec::new();
        for i in 0..8 {
            msgs.push(Arc::new(ChatMessage {
                id: format!("d:{}", 300 + i),
                item: format!("d:{}", 300 + i),
                author: "Bob".into(),
                body: format!("Unique line {i}"),
                ..Default::default()
            }));
        }
        app.state.messages = Arc::new(msgs);
        let first_batch = app.dispatch(Action::ToggleAutoTranslateRoom("discord:1:2".into()));
        assert_eq!(first_batch.len(), MAX_IN_FLIGHT);
        assert!(
            !app.translate_pending.is_empty(),
            "overflow from bounded burst must queue into translate_pending"
        );
        let queued_before = app.translate_pending.len();

        // Completing one in-flight item drains one queued item automatically!
        let (req0, item0, target0) = match &first_batch[0] {
            Effect::TranslateMessage {
                request_id,
                item,
                target_lang,
                ..
            } => (*request_id, item.clone(), target_lang.clone()),
            _ => panic!("expected Effect::TranslateMessage"),
        };
        let drained = app.dispatch(Action::TranslationReady {
            request_id: req0,
            room: "discord:1:2".into(),
            item: item0,
            target_lang: target0,
            result: Ok(("Уникальная строка".into(), Some("en".into()))),
        });
        assert_eq!(drained.len(), 1, "freed slot must drain next queued item");
        assert_eq!(app.translate_pending.len(), queued_before - 1);

        // Changing target language clears pending & in-flight immediately.
        app.dispatch(Action::SetTranslateTargetLang("de".into()));
        assert!(app.translate_pending.is_empty());
        assert!(app.translate_in_flight.is_empty());
    }

    #[test]
    fn changing_target_while_loading_retries_and_ignores_stale_result() {
        let mut app = test_app_with_message();
        let request = |app: &mut Application| {
            let effects = app.dispatch(Action::TranslateMessage("d:100".into()));
            let [
                Effect::TranslateMessage {
                    request_id,
                    target_lang,
                    ..
                },
            ] = &effects[..]
            else {
                panic!("missing translation")
            };
            (*request_id, target_lang.clone())
        };
        let old = request(&mut app);
        app.dispatch(Action::SetTranslateTargetLang("en".into()));
        let new = request(&mut app);
        assert_ne!(old, new);
        for (request_id, target_lang) in [new, old] {
            app.dispatch(Action::TranslationReady {
                request_id,
                room: "discord:1:2".into(),
                item: "d:100".into(),
                result: Ok((target_lang.clone(), None)),
                target_lang,
            });
        }
        assert!(
            matches!(&app.state.translations["d:100"].status, TranslationStatus::Ready { text, .. } if text == "en")
        );
    }

    #[test]
    fn revocation_closes_worker_permits_and_drops_queue() {
        let mut app = test_app_with_message();
        let room = "discord:1:2".to_owned();
        app.dispatch(Action::SetAutoTranslationConsent(false));
        app.dispatch(Action::SetAutoTranslateRooms(HashSet::from([room.clone()])));
        assert!(app.state.auto_translate_rooms.is_empty());
        assert!(
            app.dispatch(Action::ToggleAutoTranslateRoom(room.clone()))
                .is_empty()
        );
        app.dispatch(Action::SetAutoTranslationConsent(true));
        app.state.messages = Arc::new(
            (0..80)
                .map(|i| {
                    Arc::new(ChatMessage {
                        item: format!("d:{i}"),
                        body: format!("sample {i}"),
                        ..Default::default()
                    })
                })
                .collect(),
        );
        let jobs = app.dispatch(Action::ToggleAutoTranslateRoom(room.clone()));
        assert_eq!(jobs.len(), MAX_IN_FLIGHT);
        assert_eq!(
            app.translate_pending.len(),
            MAX_AUTO_TRANSLATE_BURST - MAX_IN_FLIGHT
        );
        let permits: Vec<_> = jobs
            .iter()
            .filter_map(|job| match job {
                Effect::TranslateMessage { request_id, .. } => app.translation_permit(*request_id),
                _ => None,
            })
            .collect();
        assert_eq!(permits.len(), MAX_IN_FLIGHT);
        app.dispatch(Action::SetAutoTranslationConsent(false));
        assert!(permits.iter().all(|p| p.has_changed().is_err()));
        assert!(app.translate_pending.is_empty());
        for job in jobs {
            if let Effect::TranslateMessage {
                request_id,
                item,
                target_lang,
                room,
                ..
            } = job
            {
                assert!(
                    app.dispatch(Action::TranslationReady {
                        request_id,
                        item,
                        target_lang,
                        room,
                        result: Ok(("old".into(), None))
                    })
                    .is_empty()
                );
            }
        }
        assert!(app.state.translations.is_empty());
        assert!(app.auto_translate_timeline(&room).is_empty());
    }
}
