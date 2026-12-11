//! Message translation actions, bounded cache lookups, and channel auto-translate.

use super::*;
use crate::translate::{
    MAX_AUTO_TRANSLATE_BURST, MAX_IN_FLIGHT, MAX_TRACKED_MESSAGES, MessageTranslation,
    TranslationStatus, effective_target_lang, normalize_target_code, truncate_text,
};

const MAX_AUTO_SEEN: usize = 512;

pub(super) struct PendingTranslation {
    pub(super) room: String,
    pub(super) item: String,
    pub(super) target_lang: String,
    pub(super) source_text: String,
}

impl Application {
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
            if !auto {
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
        self.state.translate_target_lang = normalize_target_code(&code).to_owned();
    }

    pub(super) fn set_auto_translate_rooms(&mut self, rooms: HashSet<String>) {
        self.state.auto_translate_rooms = rooms;
    }

    pub(super) fn toggle_auto_translate_room(&mut self, room: String) -> Vec<Effect> {
        if !self.state.translator_plugin {
            return vec![];
        }
        if self.state.auto_translate_rooms.remove(&room) {
            return vec![];
        }
        self.state.auto_translate_rooms.insert(room.clone());
        self.auto_translate_room_messages(&room, false)
    }

    pub(super) fn auto_translate_timeline(&mut self, room: &str) -> Vec<Effect> {
        if !self.state.translator_plugin || !self.state.auto_translate_rooms.contains(room) {
            return vec![];
        }
        self.auto_translate_room_messages(room, true)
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
    ) {
        let Some(pending) = self.translate_in_flight.remove(&request_id) else {
            return;
        };
        if pending.room != room || pending.item != item || pending.target_lang != target_lang {
            return;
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
    }

    pub(super) fn clear_translations(&mut self) {
        let had_visible = !self.state.translations.is_empty();
        self.state.translations.clear();
        self.translate_order.clear();
        self.translate_in_flight.clear();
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
}
