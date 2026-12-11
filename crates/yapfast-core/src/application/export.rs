//! Local chat history export orchestration (full Discord history + Message Logger).

use std::collections::HashSet;

use super::*;
use crate::export::{
    ChatExportData, ExportMessage, build_export_data, export_message_from_chat, resolve_timestamp,
};

pub(super) struct PendingExport {
    pub(super) request: u64,
    pub(super) room_id: String,
    pub(super) room_name: String,
    pub(super) server_name: Option<String>,
    pub(super) exported_at: String,
    pub(super) message_logger_enabled: bool,
    pub(super) local_messages: Vec<Arc<ChatMessage>>,
}

fn snowflake_sort_key(msg: &ExportMessage) -> (u64, u64) {
    let ts = resolve_timestamp(msg.timestamp, &msg.item);
    let sf = msg
        .item
        .strip_prefix("d:")
        .unwrap_or(&msg.item)
        .parse::<u64>()
        .unwrap_or(0);
    (ts, sf)
}

impl Application {
    pub(super) fn set_chat_export_plugin(&mut self, enabled: bool) -> Vec<Effect> {
        self.state.chat_export_plugin = enabled;
        if !enabled && self.pending_export.take().is_some() {
            self.state.notice = None;
            return vec![Effect::Backend(Command::Discord(
                DiscordCommand::CancelExport,
            ))];
        }
        vec![]
    }

    pub(super) fn export_chat(&mut self, room_id: String) -> Vec<Effect> {
        if !self.state.chat_export_plugin {
            return vec![];
        }
        if self.pending_export.is_some() {
            self.state.notice = Some(
                crate::clock::tr(
                    "Chat export is already in progress.",
                    "Экспорт чата уже выполняется.",
                )
                .into(),
            );
            return vec![];
        }

        let loaded_messages: Vec<Arc<ChatMessage>> =
            if self.state.selected.as_deref() == Some(room_id.as_str()) {
                self.state.messages.as_ref().clone()
            } else if let Some(aside) = self.state.aside.as_ref().filter(|a| a.room == room_id) {
                aside.messages.as_ref().clone()
            } else if let Some(shown) = self.shown.iter().find(|s| s.room == room_id) {
                shown.messages.as_ref().clone()
            } else if self.state.preview {
                self.samples.get(&room_id).cloned().unwrap_or_default()
            } else {
                Vec::new()
            };

        let room_name = self
            .state
            .rooms
            .iter()
            .find(|r| r.id == room_id)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| room_id.clone());
        let server_name = self
            .state
            .servers
            .iter()
            .find(|s| s.channels.iter().any(|ch| ch == &room_id))
            .map(|s| s.name.clone());
        let now_secs = crate::clock::now_ms() / 1000;
        let exported_at = crate::clock::full_datetime(now_secs);

        // Live Discord rooms fetch complete paginated history in the background
        // (even for unopened sidebar channels/DMs!) and merge with Message Logger.
        let is_live_discord = !self.state.preview
            && self.state.discord_user.is_some()
            && discord::parse_room(&room_id).is_some();

        if is_live_discord {
            self.export_request = self.export_request.wrapping_add(1);
            let request = self.export_request;
            self.pending_export = Some(PendingExport {
                request,
                room_id: room_id.clone(),
                room_name,
                server_name,
                exported_at,
                message_logger_enabled: self.state.message_logger,
                local_messages: loaded_messages,
            });
            self.state.notice =
                Some(crate::clock::tr("Exporting chat history…", "Экспорт истории чата…").into());
            return vec![Effect::Backend(Command::Discord(
                DiscordCommand::ExportHistory {
                    room: room_id,
                    request,
                    include_logger: self.state.message_logger,
                },
            ))];
        }

        if loaded_messages.is_empty() {
            self.state.notice = Some(
                crate::clock::tr(
                    "Open the channel first to load messages before exporting.",
                    "Сначала откройте канал, чтобы загрузить сообщения для экспорта.",
                )
                .into(),
            );
            return vec![];
        }

        let data = build_export_data(
            room_id,
            room_name,
            server_name,
            exported_at,
            self.state.message_logger,
            &loaded_messages,
            None,
        );
        vec![Effect::ExportChat(data)]
    }

    pub(super) fn export_progress_came(&mut self, room: String, request: u64, fetched: usize) {
        let Some(pending) = self.pending_export.as_ref() else {
            return;
        };
        if pending.request != request || pending.room_id != room {
            return;
        }
        let notice = if crate::clock::language() == crate::clock::Language::Russian {
            format!("Экспорт истории чата ({fetched} сообщений)…")
        } else {
            format!("Exporting chat history ({fetched} messages)…")
        };
        self.state.notice = Some(notice);
    }

    pub(super) fn export_history_ready(
        &mut self,
        room: String,
        request: u64,
        mut messages: Vec<ExportMessage>,
        mut truncated: bool,
        error: Option<String>,
    ) -> Vec<Effect> {
        let Some(pending) = self
            .pending_export
            .take_if(|p| p.request == request && p.room_id == room)
        else {
            return vec![];
        };

        // Merge any locally loaded messages (e.g., deleted entries kept in UI state)
        // missing from the HTTP fetch, deduplicating by message item ID.
        if !pending.local_messages.is_empty() {
            let mut seen: HashSet<String> = messages.iter().map(|m| m.item.clone()).collect();
            let mut added = false;
            for msg in &pending.local_messages {
                if !msg.deleted && !messages.is_empty() && error.is_none() {
                    continue;
                }
                if msg.deleted && !pending.message_logger_enabled {
                    continue;
                }
                if seen.insert(msg.item.clone()) {
                    messages.push(export_message_from_chat(msg, None));
                    added = true;
                }
            }
            if added {
                messages.sort_by_key(snowflake_sort_key);
            }
        }

        if messages.is_empty() {
            self.state.notice = Some(match error {
                Some(err) => {
                    if crate::clock::language() == crate::clock::Language::Russian {
                        format!("Не удалось экспортировать чат: {err}")
                    } else {
                        format!("Could not export chat: {err}")
                    }
                }
                None => crate::clock::tr(
                    "No messages found to export in this channel.",
                    "В этом канале нет сообщений для экспорта.",
                )
                .into(),
            });
            return vec![];
        }

        if let Some(err) = error {
            truncated = true;
            let count = messages.len();
            self.state.notice = Some(
                if crate::clock::language() == crate::clock::Language::Russian {
                    format!("Частичный экспорт ({count} сообщений): {err}")
                } else {
                    format!("Partial export ({count} messages): {err}")
                },
            );
        } else {
            self.state.notice = None;
        }

        let data = ChatExportData {
            room_id: pending.room_id,
            room_name: pending.room_name,
            server_name: pending.server_name,
            exported_at: pending.exported_at,
            message_logger_enabled: pending.message_logger_enabled,
            truncated,
            messages,
        };
        vec![Effect::ExportChat(data)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{ChatMessage, HistoricalVersion, VersionLabel};

    #[test]
    fn export_chat_respects_plugin_toggle_and_cancels_in_flight_on_disable() {
        let mut app = Application::default();
        app.state.discord_user = Some("42".into());
        app.state
            .rooms
            .push(Arc::new(crate::application::preview::preview_room(
                "discord:1:2",
                "general",
                false,
                3,
            )));
        // Plugin OFF by default -> no-op.
        assert!(
            app.dispatch(Action::ExportChat("discord:1:2".into()))
                .is_empty()
        );

        // Turn ON -> starts background full-history fetch even when channel isn't open.
        app.dispatch(Action::SetChatExportPlugin(true));
        let effects = app.dispatch(Action::ExportChat("discord:1:2".into()));
        assert_eq!(effects.len(), 1);
        assert!(matches!(
            &effects[0],
            Effect::Backend(Command::Discord(DiscordCommand::ExportHistory { room, .. }))
                if room == "discord:1:2"
        ));

        // Turning OFF mid-export emits CancelExport and clears pending state.
        let cancel = app.dispatch(Action::SetChatExportPlugin(false));
        assert_eq!(cancel.len(), 1);
        assert!(matches!(
            &cancel[0],
            Effect::Backend(Command::Discord(DiscordCommand::CancelExport))
        ));
        assert!(app.pending_export.is_none());
    }

    #[test]
    fn export_chat_notifies_when_non_discord_room_has_no_loaded_messages() {
        let mut app = Application::default();
        app.state.chat_export_plugin = true;
        app.state
            .rooms
            .push(Arc::new(crate::application::preview::preview_room(
                "discord:1:2",
                "general",
                false,
                3,
            )));
        // No discord_user linked -> falls back to local loaded messages check.
        let effects = app.dispatch(Action::ExportChat("discord:1:2".into()));
        assert!(effects.is_empty());
        assert!(app.state.notice.is_some());
    }

    #[test]
    fn export_chat_fetches_full_history_updates_progress_and_merges_deleted_messages() {
        let mut app = Application::default();
        app.state.chat_export_plugin = true;
        app.state.discord_user = Some("42".into());
        app.state.message_logger = true;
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
            id: "d:15".into(),
            item: "d:15".into(),
            author: "Bob".into(),
            body: "Locally retained deleted".into(),
            timestamp: 1_700_000_050,
            deleted: true,
            ..Default::default()
        })]);

        let effects = app.dispatch(Action::ExportChat("discord:1:2".into()));
        assert_eq!(effects.len(), 1);
        let request = match &effects[0] {
            Effect::Backend(Command::Discord(DiscordCommand::ExportHistory {
                room,
                request,
                include_logger,
            })) => {
                assert_eq!(room, "discord:1:2");
                assert!(*include_logger);
                *request
            }
            _ => panic!("expected DiscordCommand::ExportHistory"),
        };

        // Progress updates notice cleanly.
        app.apply(Event::ExportProgress {
            room: "discord:1:2".into(),
            request,
            fetched: 500,
        });
        assert!(app.state.notice.as_deref().unwrap_or("").contains("500"));

        let export_effects = app.apply(Event::ExportHistoryReady {
            room: "discord:1:2".into(),
            request,
            messages: vec![ExportMessage {
                item: "d:10".into(),
                author: "Alice".into(),
                bot: false,
                timestamp: 1_700_000_000,
                time_display: crate::clock::full_datetime(1_700_000_000),
                body: "Edited text".into(),
                edited: true,
                deleted: false,
                forwarded: false,
                reply: None,
                attachments: vec![],
                embeds: vec![],
                poll: None,
                card_texts: vec![],
                edit_history: vec![HistoricalVersion {
                    content: "Original text".into(),
                    timestamp: 1_699_999_900,
                    edited_at: None,
                    is_observed_time: false,
                    truncated: false,
                    label: VersionLabel::Original,
                }],
            }],
            truncated: false,
            error: None,
        });
        assert_eq!(export_effects.len(), 1);
        match &export_effects[0] {
            Effect::ExportChat(data) => {
                assert_eq!(data.room_name, "general");
                assert_eq!(data.messages.len(), 2);
                assert_eq!(data.messages[0].item, "d:10");
                assert_eq!(data.messages[0].edit_history[0].content, "Original text");
                assert_eq!(data.messages[1].item, "d:15");
                assert!(data.messages[1].deleted);
            }
            _ => panic!("expected Effect::ExportChat"),
        }
    }
}
