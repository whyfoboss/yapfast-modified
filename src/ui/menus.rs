//! The menus a right click opens: what they offer, and the choices made.

use yapfast_core::{
    application::{
        ChannelAsk, CommandTarget, MUTE_TIMES, MenuChoice, OwnershipInput, network_id, network_link,
    },
    chat::{
        ChannelKind, MemberChange, Muting, NotificationChange, Notifications, NotifyLevel,
        RelationshipChange,
    },
};

use super::*;

/// How a menu target names a Discord server's header, whose dropdown lists
/// some of the server menu's choices: this, then the server's id.
pub(super) const HEADER: &str = "header:";

/// How a text/DM channel header's More button names its menu: this, then the room's id.
pub(super) const CHANNEL_HEADER: &str = "channel-header:";

/// Localized labels for the channel auto-translate and export menu items.
pub(super) fn chat_tool_labels(ru: bool) -> (&'static str, &'static str) {
    if ru {
        ("Автоперевод канала", "Экспортировать чат")
    } else {
        ("Auto-translate channel", "Export Chat")
    }
}

/// How a menu target names a Discord server's "N Events" row, whose popout
/// lists the server's scheduled events: this, then the server's id.
pub(super) const EVENTS: &str = "events:";

/// How a Discord thread header's More button names its menu, before the
/// thread's room id: the header in full view, and the one beside its channel.
pub(super) const TOOLBAR: &str = "thread-toolbar:";
pub(super) const SIDEBAR: &str = "thread-sidebar:";

/// The thread a header's More menu is about, and where Discord's client says
/// a choice in it came from.
fn thread_more(id: &str) -> Option<(&str, &'static str)> {
    id.strip_prefix(TOOLBAR)
        .map(|room| (room, "Toolbar Overflow"))
        .or_else(|| {
            id.strip_prefix(SIDEBAR)
                .map(|room| (room, "Sidebar Overflow"))
        })
}

/// A menu's rows, and the submenu each opens by the row's index: empty for a
/// row without one, and none at all when no row has one, as the window's
/// ContextMenu takes them.
pub(super) type Menu = (Vec<MenuRow>, Vec<Vec<MenuRow>>);

/// A server's scheduled events as the popout under its "N Events" row lists
/// them: each one's name, and when it starts and where.
fn events(adapter: &Adapter, server: &str) -> Menu {
    let rows = adapter
        .app
        .state
        .servers
        .iter()
        .find(|found| found.id == server)
        .into_iter()
        .flat_map(|server| &server.events)
        .map(|event| {
            let when = match u64::try_from(event.start) {
                Ok(_) if event.active => super::i18n::tr("Happening now", "Идёт сейчас").to_owned(),
                Ok(start) => until(start, adapter.layout.twelve_hour_clock),
                Err(_) => String::new(),
            };
            let subtitle = match &event.location {
                Some(place) if !when.is_empty() => format!("{when} · {place}"),
                Some(place) => place.clone(),
                None => when,
            };
            MenuRow {
                id: format!("event:{}", event.id).into(),
                text: event.name.clone().into(),
                subtitle: subtitle.into(),
                plain: true,
                ..Default::default()
            }
        })
        .collect();
    (rows, Vec::new())
}

/// Whether `room_id` supports channel auto-translation and local chat export.
/// Covers listed text channels/DMs/threads, open voice text chat (when `allow_voice_chat`),
/// and unjoined threads or forum posts currently open in `state.aside` or `state.selected`.
fn supports_chat_tools(
    state: &yapfast_core::application::AppState,
    room_id: &str,
    allow_voice_chat: bool,
    allow_empty_selected: bool,
) -> bool {
    if let Some(room) = state.rooms.iter().find(|r| r.id == room_id) {
        return !room.forum
            && !room.locked
            && (!room.voice || (allow_voice_chat && state.voice_chat));
    }
    state.aside.as_ref().is_some_and(|a| a.room == room_id)
        || (state.selected.as_deref() == Some(room_id)
            && (allow_empty_selected || !state.messages.is_empty()))
}

/// What a server's, conversation's or person's menu offers; nothing for one
/// Yapfast doesn't know.
pub(super) fn menu(adapter: &Adapter, id: &str, person: bool) -> Menu {
    if let Some(place) = id.strip_prefix(BELL) {
        return Notify::of(adapter, place)
            .map_or_else(Menu::default, |notify| notify.bell(adapter));
    }
    if let Some(server) = id.strip_prefix(EVENTS) {
        return events(adapter, server);
    }
    if let Some(room_id) = id.strip_prefix(CHANNEL_HEADER) {
        let state = &adapter.app.state;
        let show_translate = state.translator_plugin;
        let show_export = state.chat_export_plugin;
        if (!show_translate && !show_export) || !supports_chat_tools(state, room_id, true, true) {
            return Menu::default();
        }
        let icons = &adapter.icons;
        let (auto_label, export_label) = chat_tool_labels(super::i18n::is_ru());
        let mut rows = Vec::with_capacity(2);
        if show_translate {
            rows.push(MenuRow {
                id: choice_id(MenuChoice::AutoTranslate).into(),
                text: auto_label.into(),
                icon: icons.translate.clone(),
                checkbox: true,
                checked: state.auto_translate_rooms.contains(room_id),
                ..Default::default()
            });
        }
        if show_export {
            rows.push(MenuRow {
                id: choice_id(MenuChoice::ExportChat).into(),
                text: export_label.into(),
                icon: icons.export.clone(),
                separated: !rows.is_empty(),
                ..Default::default()
            });
        }
        return (rows, Vec::new());
    }
    if !person && let Some(folder) = adapter.layout.local_folders.iter().find(|f| f.id == id) {
        let icons = &adapter.icons;
        let state = &adapter.app.state;
        let has_unread = !state.preview
            && state
                .servers
                .iter()
                .filter(|server| folder.servers.iter().any(|sid| sid == &server.id))
                .any(|server| {
                    server.channels.iter().any(|channel| {
                        state.rooms.iter().any(|room| {
                            room.id == *channel && (room.unread > 0 || room.mentions > 0)
                        })
                    })
                });
        let mut rows = Vec::new();
        if has_unread {
            rows.push(MenuRow {
                id: "local-folder-read".into(),
                text: super::i18n::tr("Mark as read", "Отметить прочитанным").into(),
                icon: icons.read.clone(),
                plain: true,
                ..Default::default()
            });
        }
        rows.push(MenuRow {
            id: "local-folder-ungroup".into(),
            text: super::i18n::tr("Ungroup folder", "Расформировать папку").into(),
            icon: icons.cancel.clone(),
            separated: !rows.is_empty(),
            plain: true,
            ..Default::default()
        });
        let submenus = vec![Vec::new(); rows.len()];
        return (rows, submenus);
    }
    let icons = &adapter.icons;
    let app = &adapter.app;
    let state = &app.state;
    let in_voice = voice_target(id);
    let id_is_header = id.starts_with(HEADER);
    let thread = thread_more(id);
    let mut choices = if let Some((room, user)) = in_voice {
        app.voice_person_choices(room, user)
    } else if let Some((room, _)) = thread {
        app.thread_more_choices(room)
    } else if person {
        app.person_choices(id)
    } else if let Some(server) = id.strip_prefix(HEADER) {
        app.header_choices(server)
    } else {
        app.menu_choices(id)
    };
    // Discord's menus have an icon on Copy ID alone, and on Copy Username / Display Name;
    // a person's also take its order. A call's and a thread's keep theirs.
    let plain = thread.is_none() && in_voice.is_none();
    if in_voice.is_some() {
        if let Some(pos) = choices.iter().position(|c| *c == MenuChoice::CopyId) {
            choices.insert(pos, MenuChoice::CopyDisplayName);
            choices.insert(pos, MenuChoice::CopyUsername);
        } else {
            choices.push(MenuChoice::CopyUsername);
            choices.push(MenuChoice::CopyDisplayName);
        }
    } else if person {
        choices.push(MenuChoice::CopyUsername);
        choices.push(MenuChoice::CopyDisplayName);
        if plain {
            discord_order(&mut choices);
        }
    } else if !id_is_header && !state.preview {
        let target_room_id = thread.map(|(room, _)| room).unwrap_or(id);
        let can_chat_tools = supports_chat_tools(state, target_room_id, false, thread.is_some());
        if can_chat_tools && (state.translator_plugin || state.chat_export_plugin) {
            let pos = choices
                .iter()
                .position(|c| {
                    matches!(
                        c,
                        MenuChoice::EditChannel
                            | MenuChoice::DuplicateChannel
                            | MenuChoice::CreateChannel
                            | MenuChoice::CreateCategory
                            | MenuChoice::DeleteChannel
                            | MenuChoice::CloseDm
                            | MenuChoice::LeaveGroup
                            | MenuChoice::CopyId
                    )
                })
                .unwrap_or(choices.len());
            if state.chat_export_plugin {
                choices.insert(pos, MenuChoice::ExportChat);
            }
            if state.translator_plugin {
                choices.insert(pos, MenuChoice::AutoTranslate);
            }
        }
    }
    let id = match (in_voice, thread) {
        (Some((_, user)), _) => user,
        (None, Some((room, _))) => room,
        (None, None) => id.strip_prefix(HEADER).unwrap_or(id),
    };
    let voice_person = in_voice.and_then(|(room, user)| app.voice_person(room, user));
    // Moderation names whom it's about, as Discord's does.
    let named = std::cell::OnceCell::new();
    let name = || {
        named
            .get_or_init(|| {
                state.person(id).map_or_else(
                    || super::i18n::tr("them", "пользователя").into(),
                    |person| person.name,
                )
            })
            .as_str()
    };
    let (room, user) = subjects(state, id, person);
    let in_call = state
        .rooms
        .iter()
        .any(|found| Some(&found.id) == room.as_ref() && !found.people.is_empty());
    let server = state.servers.iter().any(|server| server.id == id);
    let category = !server && state.is_category(id);
    let voice = state
        .rooms
        .iter()
        .any(|found| found.id == id && found.voice);
    let blank = slint::Image::default();
    let mut group = None;
    // Copy ID shows only with Developer Mode on, as in Discord.
    let developer_mode = adapter.layout.developer_mode;
    let mut rows: Vec<MenuRow> = choices
        .into_iter()
        .filter(|choice| developer_mode || *choice != MenuChoice::CopyId)
        .map(|choice| {
            let (text, mut icon): (String, &slint::Image) = match choice {
                MenuChoice::Timeout => (
                    format!(
                        "{} {}",
                        super::i18n::tr("Time out", "Выдать таймаут"),
                        name()
                    ),
                    &icons.timeout,
                ),
                MenuChoice::Kick => (
                    format!("{} {}", super::i18n::tr("Kick", "Выгнать"), name()),
                    &icons.kick,
                ),
                MenuChoice::Ban => (
                    format!("{} {}", super::i18n::tr("Ban", "Забанить"), name()),
                    &icons.ban,
                ),
                MenuChoice::Invite if server => (
                    super::i18n::tr("Invite to server", "Пригласить на сервер").into(),
                    &icons.befriend,
                ),
                MenuChoice::CreateChannel if server || category => (
                    super::i18n::tr("Create channel", "Создать канал").into(),
                    &icons.create,
                ),
                MenuChoice::CreateChannel if voice => (
                    super::i18n::tr("Create voice channel", "Создать голосовой канал").into(),
                    &icons.create,
                ),
                MenuChoice::EditChannel if category => (
                    super::i18n::tr("Edit category", "Изменить категорию").into(),
                    &icons.edit,
                ),
                MenuChoice::DeleteChannel if category => (
                    super::i18n::tr("Delete category", "Удалить категорию").into(),
                    &icons.delete,
                ),
                choice => {
                    let (text, icon) = label(icons, choice, in_call);
                    (text.to_owned(), icon)
                }
            };
            // A line goes between groups: what it does, then how this
            // account stands with someone, then notifications, roles,
            // copying, and moderation; a channel's management, then deleting it.
            let starts = match choice {
                MenuChoice::InviteToServer
                | MenuChoice::AddFriend
                | MenuChoice::AcceptFriend
                | MenuChoice::CancelFriendRequest
                | MenuChoice::Unfriend
                | MenuChoice::Ignore
                | MenuChoice::Unignore
                | MenuChoice::Block
                | MenuChoice::Unblock => 1,
                MenuChoice::Mute
                | MenuChoice::Unmute
                | MenuChoice::ChannelMute
                | MenuChoice::ChannelNotifications
                | MenuChoice::MuteServer
                | MenuChoice::UnmuteServer
                | MenuChoice::ServerNotifications
                | MenuChoice::ShowAllChannels
                | MenuChoice::HideMuted => 2,
                MenuChoice::CopyLink
                | MenuChoice::CopyUsername
                | MenuChoice::CopyDisplayName
                | MenuChoice::CopyId
                | MenuChoice::JoinThread
                | MenuChoice::LeaveThread
                | MenuChoice::Invite
                | MenuChoice::PinChannel
                | MenuChoice::UnpinChannel
                | MenuChoice::AddToChannelList
                | MenuChoice::RemoveFromChannelList
                | MenuChoice::UnfollowCategory => 3,
                MenuChoice::ServerNickname | MenuChoice::Roles | MenuChoice::MoveTo => 4,
                MenuChoice::Apps => 10,
                MenuChoice::LocalMute
                | MenuChoice::SoundboardMute
                | MenuChoice::SelfMute
                | MenuChoice::SelfDeafen => 8,
                MenuChoice::ServerMute
                | MenuChoice::ServerDeafen
                | MenuChoice::Disconnect
                | MenuChoice::Timeout
                | MenuChoice::RemoveTimeout
                | MenuChoice::Kick
                | MenuChoice::Ban => 5,
                // Its own group, as in Discord's.
                MenuChoice::TransferOwnership => 9,
                MenuChoice::ServerSettings
                | MenuChoice::EditServerProfile
                | MenuChoice::CreateChannel
                | MenuChoice::CreateCategory
                | MenuChoice::EditChannel
                | MenuChoice::DuplicateChannel => 6,
                MenuChoice::DeleteChannel | MenuChoice::LeaveServer | MenuChoice::LeaveGroup => 7,
                MenuChoice::AutoTranslate | MenuChoice::ExportChat => 11,
                _ => 0,
            };
            // Keep icons on Copy ID / Username / Display Name and on our chat tools
            // so Auto-translate and Export Chat stand out cleanly in channel/DM menus.
            if plain
                && !matches!(
                    choice,
                    MenuChoice::CopyId
                        | MenuChoice::CopyUsername
                        | MenuChoice::CopyDisplayName
                        | MenuChoice::AutoTranslate
                        | MenuChoice::ExportChat
                )
            {
                icon = &blank;
            }
            let separated = group.replace(starts).is_some_and(|last| last != starts);
            let notifications = || app.server_notifications(id);
            let subtitle = match choice {
                MenuChoice::AddNote => {
                    super::i18n::tr("Only visible to you", "Видна только вам").into()
                }
                MenuChoice::UnmuteServer => notifications()
                    .and_then(|notifications| notifications.own.muted_until)
                    .map(|until| muted_until(until / 1000, adapter.layout.twelve_hour_clock))
                    .unwrap_or_default(),
                MenuChoice::ServerNotifications => notifications()
                    .map(|notifications| {
                        let own = notifications.own;
                        level_name(own.level.unwrap_or(own.inherited)).to_owned()
                    })
                    .unwrap_or_default(),
                _ => String::new(),
            };
            let checkbox = matches!(
                choice,
                MenuChoice::ShowAllChannels
                    | MenuChoice::HideMuted
                    | MenuChoice::LocalMute
                    | MenuChoice::SoundboardMute
                    | MenuChoice::SelfMute
                    | MenuChoice::SelfDeafen
                    | MenuChoice::ServerMute
                    | MenuChoice::ServerDeafen
                    | MenuChoice::AutoTranslate
            );
            let checked = match choice {
                MenuChoice::ShowAllChannels => {
                    notifications().is_some_and(|known| known.show_all == Some(true))
                }
                MenuChoice::HideMuted => notifications().is_some_and(|known| known.hide_muted),
                MenuChoice::LocalMute => yapfast_core::volume::muted(id),
                MenuChoice::SoundboardMute => yapfast_core::volume::soundboard_muted(id),
                MenuChoice::SelfMute => state.voice.muted,
                MenuChoice::SelfDeafen => state.voice.deafened,
                MenuChoice::ServerMute => voice_person.is_some_and(|person| person.server_muted),
                MenuChoice::ServerDeafen => {
                    voice_person.is_some_and(|person| person.server_deafened)
                }
                MenuChoice::AutoTranslate => state.auto_translate_rooms.contains(id),
                _ => false,
            };
            MenuRow {
                id: choice_id(choice).into(),
                // A mute row clicked itself mutes until it's turned back on,
                // as Discord's does; its submenu offers the times.
                click_id: match choice {
                    MenuChoice::Mute | MenuChoice::MuteServer => mute_id(Muting::Always),
                    _ => String::new(),
                }
                .into(),
                text: text.into(),
                subtitle: subtitle.into(),
                icon: icon.clone(),
                danger: matches!(
                    choice,
                    MenuChoice::Unfriend
                        | MenuChoice::Block
                        | MenuChoice::Timeout
                        | MenuChoice::Kick
                        | MenuChoice::Ban
                        | MenuChoice::ServerMute
                        | MenuChoice::ServerDeafen
                        | MenuChoice::Disconnect
                        | MenuChoice::DeleteChannel
                        | MenuChoice::LeaveServer
                        | MenuChoice::LeaveGroup
                        | MenuChoice::TransferOwnership
                ),
                separated,
                checkbox,
                checked,
                plain,
                ..Default::default()
            }
        })
        .collect();
    // A conversation's and a server's menu always starts with Mark as read,
    // greyed when there is nothing to read.
    let listed = !person
        && plain
        && !adapter.app.state.preview
        && !id_is_header
        && (server || state.rooms.iter().any(|found| found.id == id));
    if listed
        && !rows
            .iter()
            .any(|row| row.id == choice_id(MenuChoice::MarkRead))
    {
        rows.insert(
            0,
            MenuRow {
                id: choice_id(MenuChoice::MarkRead).into(),
                text: super::i18n::tr("Mark as read", "Отметить прочитанным").into(),
                disabled: true,
                plain,
                ..Default::default()
            },
        );
        if let Some(next) = rows.get_mut(1) {
            next.separated = true;
        }
    }
    let can_open_in_tab = adapter.layout.tabs_plugin
        && !person
        && in_voice.is_none()
        && !id_is_header
        && !category
        && (server
            || thread.is_some()
            || state.rooms.iter().any(|r| r.id == id && !r.locked)
            || state
                .threads
                .iter()
                .any(|tl| tl.room == id || tl.archived.iter().any(|t| t.room == id)));
    if can_open_in_tab {
        let insert_at = usize::from(
            rows.first()
                .is_some_and(|r| r.id == choice_id(MenuChoice::MarkRead)),
        );
        let had_after = insert_at < rows.len();
        rows.insert(
            insert_at,
            MenuRow {
                id: "ui:open-in-new-tab".into(),
                text: super::i18n::tr("Open in new tab", "Открыть в новой вкладке").into(),
                separated: insert_at > 0,
                plain,
                ..Default::default()
            },
        );
        if had_after {
            rows[insert_at + 1].separated = true;
        }
    }
    if let Some((room, user)) = in_voice
        && adapter.layout.media_fx.call.echo
        && state.voice.media.session != 0
        && state.voice.room.as_deref() == Some(room)
        && let Some(p) = state
            .voice
            .participants
            .iter()
            .find(|p| p.id == user && !p.local && p.connected)
        && let Ok(person) = p.person.parse::<u64>()
        && !yapfast_core::volume::muted(&p.person)
    {
        let text = if state.voice.media.relay == person {
            super::i18n::tr("Stop repeating", "Остановить повтор")
        } else {
            super::i18n::tr("Repeat voice", "Повторять голос")
        };
        rows.insert(
            0,
            MenuRow {
                id: "ui:relay".into(),
                text: text.into(),
                plain,
                ..Default::default()
            },
        );
    }
    if let Some((voice_room, voice_user)) = in_voice
        && state.voice.active()
        && state.voice.room.as_deref() == Some(voice_room)
        && state
            .voice
            .participants
            .iter()
            .any(|p| p.id == voice_user && p.streaming && !p.local)
        && !state.voice.watching.iter().any(|w| w.user == voice_user)
    {
        let had_rows = !rows.is_empty();
        rows.insert(
            0,
            MenuRow {
                id: "ui:add-stream".into(),
                text: super::i18n::tr("Add stream", "Добавить стрим").into(),
                plain,
                ..Default::default()
            },
        );
        if had_rows {
            rows[1].separated = true;
        }
    }
    let notify = Notify::of(adapter, id);
    if let Some(notify) = &notify {
        for row in &mut rows {
            notify.dress(adapter, row);
        }
    }
    let submenus = rows
        .iter()
        .map(|row| {
            if row.id == choice_id(MenuChoice::Mute) || row.id == choice_id(MenuChoice::MuteServer)
            {
                mute_times()
            } else if row.id == choice_id(MenuChoice::ServerNotifications) {
                notification_rows(app, id)
            } else if row.id == choice_id(MenuChoice::Roles) {
                role_rows(adapter, id)
            } else if row.id == choice_id(MenuChoice::Apps) {
                // A person's run in the open room; a DM's in the DM.
                let place = if person {
                    state.selected.as_deref()
                } else {
                    Some(id)
                };
                app_rows(app, place)
            } else if row.id == choice_id(MenuChoice::InviteToServer) {
                invite_rows(app, user.as_deref())
            } else if let (true, Some((room, user))) =
                (row.id == choice_id(MenuChoice::MoveTo), in_voice)
            {
                move_rows(app, room, user)
            } else if let Some(notify) = &notify {
                notify.submenu(&row.id)
            } else {
                vec![]
            }
        })
        .collect();
    (rows, submenus)
}

/// What a menu row says for a choice, and its icon.
fn label(icons: &Icons, choice: MenuChoice, in_call: bool) -> (&'static str, &slint::Image) {
    use super::i18n::tr;
    match choice {
        MenuChoice::MarkRead => (tr("Mark as read", "Отметить прочитанным"), &icons.read),
        MenuChoice::JoinVoice => (tr("Join voice", "Войти в голосовой"), &icons.call),
        MenuChoice::OpenChat => (tr("Open chat", "Открыть чат"), &icons.chat),
        MenuChoice::Profile => (tr("Profile", "Профиль"), &icons.profile),
        MenuChoice::Message => (tr("Message", "Написать"), &icons.dm),
        MenuChoice::AddFriend => (tr("Add friend", "Добавить в друзья"), &icons.befriend),
        MenuChoice::AcceptFriend => (
            tr("Accept friend request", "Принять запрос в друзья"),
            &icons.befriend,
        ),
        MenuChoice::CancelFriendRequest => (
            tr("Cancel friend request", "Отменить запрос в друзья"),
            &icons.cancel,
        ),
        MenuChoice::Pin => (tr("Pin", "Закрепить"), &icons.pin),
        MenuChoice::Unpin => (tr("Unpin", "Открепить"), &icons.unpin),
        MenuChoice::Call if in_call => (tr("Join call", "Присоединиться к звонку"), &icons.call),
        MenuChoice::Call => (tr("Start call", "Позвонить"), &icons.call),
        MenuChoice::AddNote => (tr("Add note", "Добавить заметку"), &icons.note),
        MenuChoice::AddNickname => (
            tr("Add friend nickname", "Добавить псевдоним друга"),
            &icons.nickname,
        ),
        MenuChoice::EditNickname => (
            tr("Change friend nickname", "Изменить псевдоним друга"),
            &icons.nickname,
        ),
        MenuChoice::CloseDm => (tr("Close DM", "Закрыть ЛС"), &icons.cancel),
        MenuChoice::LeaveGroup => (tr("Leave group", "Покинуть группу"), &icons.leave),
        MenuChoice::InviteToServer => (
            tr("Invite to server", "Пригласить на сервер"),
            &icons.befriend,
        ),
        MenuChoice::Apps => (tr("Apps", "Приложения"), &icons.settings),
        MenuChoice::Unfriend => (tr("Remove friend", "Удалить из друзей"), &icons.unfriend),
        MenuChoice::Ignore => (tr("Ignore", "Игнорировать"), &icons.ignore),
        MenuChoice::Unignore => (tr("Stop ignoring", "Не игнорировать"), &icons.ignore),
        MenuChoice::Block => (tr("Block", "Заблокировать"), &icons.block),
        MenuChoice::Unblock => (tr("Unblock", "Разблокировать"), &icons.block),
        MenuChoice::Mute => (tr("Mute", "Заглушить"), &icons.mute),
        MenuChoice::Unmute => (tr("Unmute", "Включить звук"), &icons.unmute),
        MenuChoice::CopyLink => (tr("Copy link", "Копировать ссылку"), &icons.copy),
        MenuChoice::CopyUsername => (
            tr("Copy Username", "Копировать имя пользователя"),
            &icons.copy,
        ),
        MenuChoice::CopyDisplayName => (
            tr("Copy Display Name", "Копировать отображаемое имя"),
            &icons.copy,
        ),
        MenuChoice::CopyId => (tr("Copy ID", "Копировать ID"), &icons.id),
        MenuChoice::Mention => (tr("Mention", "Упомянуть"), &icons.mention),
        MenuChoice::ServerNickname => (tr("Change nickname", "Изменить никнейм"), &icons.rename),
        MenuChoice::Roles => (tr("Roles", "Роли"), &icons.roles),
        MenuChoice::RemoveTimeout => (tr("Remove timeout", "Снять таймаут"), &icons.timeout),
        MenuChoice::Timeout => (tr("Time out", "Таймаут"), &icons.timeout),
        MenuChoice::Kick => (tr("Kick", "Выгнать"), &icons.kick),
        MenuChoice::Ban => (tr("Ban", "Забанить"), &icons.ban),
        MenuChoice::TransferOwnership => {
            (tr("Transfer Ownership", "Передать владение"), &icons.crown)
        }
        MenuChoice::LocalMute => (tr("Mute", "Заглушить для себя"), &icons.mic_off),
        MenuChoice::SelfMute => (tr("Mute", "Выключить микрофон"), &icons.mic_off),
        MenuChoice::SoundboardMute => (
            tr("Mute Soundboard", "Заглушить звуковую панель"),
            &icons.soundboard,
        ),
        MenuChoice::SelfDeafen => (tr("Deafen", "Отключить звук"), &icons.deafen),
        MenuChoice::MoveTo => (tr("Move to", "Переместить в"), &icons.move_to),
        MenuChoice::ServerMute => (tr("Server mute", "Заглушить на сервере"), &icons.mic_off),
        MenuChoice::ServerDeafen => (
            tr("Server deafen", "Отключить звук на сервере"),
            &icons.deafen,
        ),
        MenuChoice::Disconnect => (tr("Disconnect", "Отключить"), &icons.disconnect),
        // Notify::dress names these.
        MenuChoice::ChannelMute => (tr("Mute", "Заглушить"), &icons.mute),
        MenuChoice::ChannelNotifications => (
            tr("Notification settings", "Настройки уведомлений"),
            &icons.unmute,
        ),
        MenuChoice::MuteServer => (tr("Mute server", "Заглушить сервер"), &icons.mute),
        MenuChoice::UnmuteServer => (tr("Unmute server", "Включить уведомления"), &icons.unmute),
        MenuChoice::ServerNotifications => (
            tr("Notification settings", "Настройки уведомлений"),
            &icons.unmute,
        ),
        MenuChoice::ShowAllChannels => {
            (tr("Show all channels", "Показать все каналы"), &icons.show)
        }
        MenuChoice::HideMuted => (
            tr("Hide muted channels", "Скрыть заглушённые каналы"),
            &icons.ignore,
        ),
        // A server's says so above.
        MenuChoice::Invite => (
            tr("Invite to channel", "Пригласить в канал"),
            &icons.befriend,
        ),
        MenuChoice::PinChannel => (
            tr("Pin channel to top", "Закрепить канал наверху"),
            &icons.pin,
        ),
        MenuChoice::UnpinChannel => (tr("Unpin channel", "Открепить канал"), &icons.unpin),
        MenuChoice::AddToChannelList => (
            tr("Add to channel list", "Добавить в список каналов"),
            &icons.show,
        ),
        MenuChoice::RemoveFromChannelList => (
            tr("Remove from channel list", "Убрать из списка каналов"),
            &icons.ignore,
        ),
        MenuChoice::UnfollowCategory => (
            tr("Unfollow channel category", "Отписаться от категории"),
            &icons.ignore,
        ),
        // A server's and a voice channel's say so above.
        MenuChoice::CreateChannel => (
            tr("Create text channel", "Создать текстовый канал"),
            &icons.create,
        ),
        MenuChoice::CreateCategory => (
            tr("Create category", "Создать категорию"),
            &icons.create_category,
        ),
        // A category's say so above.
        MenuChoice::EditChannel => (tr("Edit channel", "Изменить канал"), &icons.edit),
        MenuChoice::DuplicateChannel => (
            tr("Duplicate channel", "Дублировать канал"),
            &icons.duplicate,
        ),
        MenuChoice::DeleteChannel => (tr("Delete channel", "Удалить канал"), &icons.delete),
        MenuChoice::LeaveServer => (tr("Leave server", "Покинуть сервер"), &icons.leave),
        MenuChoice::JoinThread => (tr("Join thread", "Присоединиться к ветке"), &icons.thread),
        MenuChoice::LeaveThread => (tr("Leave thread", "Покинуть ветку"), &icons.leave),
        MenuChoice::EditServerProfile => (
            tr("Edit server profile", "Профиль на сервере"),
            &icons.rename,
        ),
        MenuChoice::ServerSettings => (tr("Server settings", "Настройки сервера"), &icons.settings),
        MenuChoice::AutoTranslate => (chat_tool_labels(super::i18n::is_ru()).0, &icons.translate),
        MenuChoice::ExportChat => (chat_tool_labels(super::i18n::is_ru()).1, &icons.export),
    }
}

/// Where a choice goes in Discord's member menu: Profile, Mention, Message,
/// Start call and Add note; then Invite to server and how this account
/// stands with them; then the server's nickname and roles; then what the call
/// and moderation offer; Copy ID last. What a DM adds as a conversation comes
/// before them all.
fn discord_rank(choice: MenuChoice) -> u8 {
    match choice {
        MenuChoice::MarkRead | MenuChoice::JoinVoice | MenuChoice::OpenChat => 0,
        MenuChoice::Profile => 1,
        MenuChoice::Mention => 2,
        MenuChoice::Message => 3,
        MenuChoice::Call => 4,
        MenuChoice::AddNote => 5,
        MenuChoice::AddNickname | MenuChoice::EditNickname => 6,
        MenuChoice::EditServerProfile => 7,
        MenuChoice::Apps => 10,
        MenuChoice::InviteToServer => 11,
        MenuChoice::AddFriend
        | MenuChoice::AcceptFriend
        | MenuChoice::CancelFriendRequest
        | MenuChoice::Unfriend => 12,
        MenuChoice::Ignore | MenuChoice::Unignore => 13,
        MenuChoice::Block | MenuChoice::Unblock => 14,
        MenuChoice::ServerNickname => 20,
        MenuChoice::Roles => 21,
        MenuChoice::CopyLink => 99,
        MenuChoice::CopyUsername => 100,
        MenuChoice::CopyDisplayName => 101,
        MenuChoice::CopyId => 102,
        _ => 50,
    }
}

/// Puts a person's choices in Discord's order.
pub(super) fn discord_order(choices: &mut [MenuChoice]) {
    choices.sort_by_key(|choice| discord_rank(*choice));
}

/// A server member's roles submenu, built as it opens: every role of the
/// server, highest first, ticked for those they hold, and greyed for those
/// this account may not give or take, as Discord shows them.
fn role_rows(adapter: &Adapter, user: &str) -> Vec<MenuRow> {
    let Some(place) = adapter.app.state.selected.as_deref() else {
        return vec![];
    };
    adapter
        .app
        .role_choices(place, user)
        .into_iter()
        // As Discord's list: a role this account can't give or take shows
        // only while the member holds it, and can't be changed.
        .filter(|choice| choice.grantable || choice.held)
        .map(|choice| MenuRow {
            id: format!("{ROLE}{}", choice.role.id).into(),
            text: choice.role.name.into(),
            checkbox: true,
            checked: choice.held,
            disabled: !choice.grantable,
            ..Default::default()
        })
        .collect()
}

/// What a role's row in the roles submenu reports, before the role's id.
const ROLE: &str = "role:";

/// Someone's Invite to server submenu, built as it opens: the servers they
/// may be invited to, by name, in the rail's order. A DM's is its person's.
fn invite_rows(app: &Application, user: Option<&str>) -> Vec<MenuRow> {
    let Some(user) = user else {
        return vec![];
    };
    app.invite_servers(user)
        .into_iter()
        .map(|server| MenuRow {
            id: format!("{INVITE_TO}{}", server.id).into(),
            text: server.name.as_str().into(),
            ..Default::default()
        })
        .collect()
}

/// Someone's Apps submenu, built as it opens: the user commands `place`'s
/// command index offers, each with its app's name under it.
fn app_rows(app: &Application, place: Option<&str>) -> Vec<MenuRow> {
    let Some(place) = place else {
        return vec![];
    };
    app.commands_for_target(place, CommandTarget::User)
        .into_iter()
        .map(|command| MenuRow {
            id: format!("{APP}{}", command.command).into(),
            text: command.name.into(),
            subtitle: command.app_name.into(),
            plain: true,
            ..Default::default()
        })
        .collect()
}

/// What a command's row in the Apps submenu reports, before the command's id.
const APP: &str = "app:";

/// What a server's row in the Invite to server submenu reports, before the
/// server's id.
const INVITE_TO: &str = "invite-to:";

/// How someone's menu in a voice channel names its target: this, the
/// channel's room id, `/`, and their id, which has no `/`.
const IN_VOICE: &str = "in-voice:";

/// The voice channel and the person a voice channel's menu is about.
fn voice_target(target: &str) -> Option<(&str, &str)> {
    target.strip_prefix(IN_VOICE)?.rsplit_once('/')
}

/// Someone's Move to submenu, built as it opens: the voice channels they
/// may be moved to, by name, in the channel list's order.
fn move_rows(app: &Application, room: &str, user: &str) -> Vec<MenuRow> {
    app.move_targets(room, user)
        .into_iter()
        .map(|(room, name)| MenuRow {
            id: format!("{MOVE_TO}{room}").into(),
            text: name.into(),
            ..Default::default()
        })
        .collect()
}

/// What a channel's row in the Move to submenu reports, before its room id.
const MOVE_TO: &str = "move-to:";
/// The header's bell names its menu by the open channel's room id after this.
const BELL: &str = "notifications:";

/// The ids of the notification levels a channel's or category's choices offer.
const LEVELS: [(&str, Option<NotifyLevel>); 4] = [
    ("level-default", None),
    ("level-all", Some(NotifyLevel::All)),
    ("level-mentions", Some(NotifyLevel::Mentions)),
    ("level-nothing", Some(NotifyLevel::Nothing)),
];

/// A Discord server channel's or category's notification choices, which its
/// menu and the header's bell build alike: muting it for a time, or
/// unmuting it, and which of its messages notify.
pub(super) struct Notify {
    category: bool,
    /// A channel listed under a category, whose default is the category's.
    in_category: bool,
    settings: Notifications,
}

impl Notify {
    /// Nothing for a place that isn't a Discord server channel or category.
    pub(super) fn of(adapter: &Adapter, place: &str) -> Option<Self> {
        let app = &adapter.app;
        let settings = app.notifications(place)?;
        discord::parse_room(place)?;
        Some(Self {
            category: !app.state.rooms.iter().any(|room| room.id == place),
            in_category: app.category_of(place).is_some(),
            settings,
        })
    }

    fn kind(&self) -> &'static str {
        if self.category {
            super::i18n::tr("category", "категорию")
        } else {
            super::i18n::tr("channel", "канал")
        }
    }

    /// The bell's menu: muting, then the levels.
    fn bell(&self, adapter: &Adapter) -> Menu {
        let mut rows = vec![self.mute_row(adapter)];
        let mut levels = self.levels();
        if let Some(first) = levels.first_mut() {
            first.separated = true;
        }
        rows.extend(levels);
        let submenus = rows.iter().map(|row| self.submenu(&row.id)).collect();
        (rows, submenus)
    }

    /// Mute for a time, in a submenu, or while muted, unmute, saying till when.
    fn mute_row(&self, adapter: &Adapter) -> MenuRow {
        let icons = &adapter.icons;
        let muted = self.settings.muted;
        MenuRow {
            id: choice_id(MenuChoice::ChannelMute).into(),
            // Clicked itself, it mutes until it's turned back on, as Discord's
            // does; while muted it has no submenu, and a click unmutes it.
            click_id: if muted {
                String::new()
            } else {
                mute_id(Muting::Always)
            }
            .into(),
            text: format!(
                "{} {}",
                if muted {
                    super::i18n::tr("Unmute", "Включить звук")
                } else {
                    super::i18n::tr("Mute", "Заглушить")
                },
                self.kind()
            )
            .into(),
            subtitle: self
                .settings
                .muted_until
                .map(|until| muted_until(until / 1000, adapter.layout.twelve_hour_clock))
                .unwrap_or_default()
                .into(),
            icon: if muted {
                icons.unmute.clone()
            } else {
                icons.mute.clone()
            },
            ..Default::default()
        }
    }

    /// The levels, the one chosen checked; following the category's or the
    /// server's says which that is.
    fn levels(&self) -> Vec<MenuRow> {
        LEVELS
            .into_iter()
            .map(|(id, level)| MenuRow {
                id: id.into(),
                text: match level {
                    None if self.in_category => {
                        super::i18n::tr("Use category default", "Как в категории")
                    }
                    None => super::i18n::tr("Use server default", "Как на сервере"),
                    Some(level) => level_name(level),
                }
                .into(),
                subtitle: match level {
                    None => level_name(self.settings.inherited).into(),
                    Some(_) => SharedString::default(),
                },
                checked: self.settings.level == level,
                ..Default::default()
            })
            .collect()
    }

    /// Names a channel's or category's own rows in its menu.
    fn dress(&self, adapter: &Adapter, row: &mut MenuRow) {
        if row.id == choice_id(MenuChoice::ChannelMute) {
            let separated = row.separated;
            *row = MenuRow {
                separated,
                ..self.mute_row(adapter)
            };
        } else if row.id == choice_id(MenuChoice::ChannelNotifications) {
            row.subtitle =
                level_name(self.settings.level.unwrap_or(self.settings.inherited)).into();
        }
    }

    /// What choosing a row of its choices, by its id, changes.
    pub(super) fn change(&self, id: &str) -> Option<NotificationChange> {
        if let Some((_, level)) = LEVELS.into_iter().find(|(level, _)| *level == id) {
            Some(NotificationChange::Level(level))
        } else if let Some(muting) = MUTE_TIMES.into_iter().find(|&muting| mute_id(muting) == id) {
            Some(NotificationChange::Mute(muting))
        } else if id == choice_id(MenuChoice::ChannelMute) && self.settings.muted {
            Some(NotificationChange::Mute(Muting::Off))
        } else {
            None
        }
    }

    /// The submenu of a row of its choices: how long to mute for, unless
    /// muted, or the levels.
    fn submenu(&self, id: &str) -> Vec<MenuRow> {
        if id == choice_id(MenuChoice::ChannelMute) && !self.settings.muted {
            mute_times()
        } else if id == choice_id(MenuChoice::ChannelNotifications) {
            self.levels()
        } else {
            vec![]
        }
    }
}

fn level_name(level: NotifyLevel) -> &'static str {
    match level {
        NotifyLevel::All => super::i18n::tr("All messages", "Все сообщения"),
        NotifyLevel::Mentions => super::i18n::tr("Only @mentions", "Только @упоминания"),
        NotifyLevel::Nothing => super::i18n::tr("Nothing", "Ничего"),
    }
}

/// The levels a server's notification submenu offers, the one that
/// applies checked, then its switches.
fn notification_rows(app: &Application, server: &str) -> Vec<MenuRow> {
    let Some(notifications) = app.server_notifications(server) else {
        return vec![];
    };
    let own = notifications.own;
    let current = own.level.unwrap_or(own.inherited);
    // A server has no default above it.
    let levels = LEVELS.into_iter().filter_map(|(id, level)| {
        let level = level?;
        Some(MenuRow {
            id: id.into(),
            text: level_name(level).into(),
            checked: level == current,
            ..Default::default()
        })
    });
    let switch = |id: &str, text: &str, on: bool, separated: bool| MenuRow {
        id: id.into(),
        text: text.into(),
        checkbox: true,
        checked: on,
        separated,
        ..Default::default()
    };
    levels
        .chain([
            switch(
                SUPPRESS_EVERYONE,
                super::i18n::tr(
                    "Suppress @everyone and @here",
                    "Подавлять @everyone и @here",
                ),
                notifications.suppress_everyone,
                true,
            ),
            switch(
                SUPPRESS_ROLES,
                super::i18n::tr("Suppress all role @mentions", "Подавлять все @роли"),
                notifications.suppress_roles,
                false,
            ),
        ])
        .collect()
}

const SUPPRESS_EVERYONE: &str = "suppress-everyone";
const SUPPRESS_ROLES: &str = "suppress-roles";

/// When a mute ends, as its Unmute row says it.
fn muted_until(seconds: u64, twelve_hour: bool) -> String {
    format!(
        "{} {}",
        super::i18n::tr("Muted until", "Заглушено до"),
        until(seconds, twelve_hour)
    )
}

/// When something ends, a Unix time: the time today, or the day too.
pub(super) fn until(seconds: u64, twelve_hour: bool) -> String {
    let now = yapfast_core::clock::now_ms() / 1000;
    let time = yapfast_core::clock::time_on(seconds, twelve_hour);
    let on = yapfast_core::clock::day(seconds);
    if on == yapfast_core::clock::day(now) {
        time
    } else {
        format!("{on}, {time}")
    }
}

/// How long [`MenuChoice::Mute`] mutes for, as its submenu offers.
fn mute_times() -> Vec<MenuRow> {
    MUTE_TIMES
        .into_iter()
        .map(|muting| MenuRow {
            id: mute_id(muting).into(),
            text: if super::i18n::is_ru() {
                match muting {
                    Muting::Minutes(15) => "На 15 минут".into(),
                    Muting::Minutes(60) => "На 1 час".into(),
                    Muting::Minutes(minutes) if minutes % 60 == 0 => {
                        format!("На {} ч.", minutes / 60).into()
                    }
                    Muting::Minutes(minutes) => format!("На {minutes} мин.").into(),
                    Muting::Always | Muting::Off => "Пока не включу обратно".into(),
                }
            } else {
                match muting {
                    Muting::Minutes(15) => "For 15 minutes".into(),
                    Muting::Minutes(60) => "For 1 hour".into(),
                    Muting::Minutes(minutes) if minutes % 60 == 0 => {
                        format!("For {} hours", minutes / 60).into()
                    }
                    Muting::Minutes(minutes) => format!("For {minutes} minutes").into(),
                    Muting::Always | Muting::Off => "Until I turn it back on".into(),
                }
            },
            ..Default::default()
        })
        .collect()
}

/// Shows a menu in the window, its submenus only when a row has one.
pub(super) fn show(window: &YapfastWindow, (rows, submenus): Menu) {
    let submenus: Vec<ModelRc<MenuRow>> = if submenus.iter().all(Vec::is_empty) {
        vec![]
    } else {
        submenus
            .into_iter()
            .map(|rows| {
                if rows.is_empty() {
                    ModelRc::default()
                } else {
                    ModelRc::new(VecModel::from(rows))
                }
            })
            .collect()
    };
    window.set_menu_rows(ModelRc::new(VecModel::from(rows)));
    window.set_menu_submenus(ModelRc::new(VecModel::from(submenus)));
}

/// Ticks or unticks the checkbox row `id` in the menu showing, as choosing
/// it does while the menu stays open; whether it's ticked now, when there
/// was one.
pub(super) fn toggle(window: &YapfastWindow, id: &str) -> Option<bool> {
    let flip = |rows: ModelRc<MenuRow>| {
        let index = rows.iter().position(|row| row.checkbox && row.id == id)?;
        let mut row = rows.row_data(index)?;
        row.checked = !row.checked;
        let checked = row.checked;
        rows.set_row_data(index, row);
        Some(checked)
    };
    std::iter::once(window.get_menu_rows())
        .chain(window.get_menu_submenus().iter())
        .find_map(flip)
}

fn user_handle_and_name(adapter: &Adapter, target: &str, place: Option<&str>) -> (String, String) {
    #[cfg(not(feature = "discord"))]
    let _ = place;
    let state = &adapter.app.state;
    if let Some(profile_view) = &state.profile
        && profile_view.profile.id == target
    {
        let handle = if profile_view.profile.handle.is_empty() {
            profile_view.profile.id.clone()
        } else {
            profile_view.profile.handle.clone()
        };
        return (handle, profile_view.profile.name.clone());
    }
    #[cfg(feature = "discord")]
    if let Some(names) = &state.discord_names {
        let read = names.read();
        let username = read.username(target).map(str::to_owned);
        let name = place
            .and_then(|guild| read.name(guild, target))
            .or_else(|| read.user_name(target))
            .map(str::to_owned);
        if let (Some(u), Some(n)) = (username.clone(), name.clone()) {
            return (u, n);
        }
        if let Some(u) = username {
            return (u.clone(), name.unwrap_or(u));
        }
        if let Some(n) = name {
            return (n.clone(), n);
        }
    }
    if let Some(person) = state.person(target) {
        let username = person.username.clone().unwrap_or_else(|| {
            if target.starts_with('@') {
                target.to_owned()
            } else {
                person.name.clone()
            }
        });
        return (username, person.name);
    }
    if let Some(friend) = state.friends.iter().find(|f| f.id == target) {
        return (friend.id.clone(), friend.name.clone());
    }
    (target.to_owned(), target.to_owned())
}

/// Carries out the choice a menu reports by its row's id.
pub(super) fn choose(
    adapter: &mut Adapter,
    window: &YapfastWindow,
    target: String,
    person: bool,
    id: &str,
) {
    // The events popout only lists them.
    if target.starts_with(EVENTS) {
        return;
    }
    // A checkbox shows its new state at once, as the menu stays open.
    let ticked = toggle(window, id);
    if !person && id == "local-folder-read" {
        let server_ids: Vec<String> = adapter
            .layout
            .local_folders
            .iter()
            .find(|folder| folder.id == target)
            .map(|folder| folder.servers.clone())
            .unwrap_or_default();
        for server_id in server_ids {
            adapter.action(window, Action::MarkRead(server_id));
        }
        return;
    }
    if !person && id == "local-folder-ungroup" {
        let Adapter { app, layout, .. } = &mut *adapter;
        if super::refresh::ungroup_local_folder(
            &app.state,
            &mut layout.server_rail_order,
            &mut layout.local_folders,
            &mut layout.open_folders,
            &target,
        ) {
            adapter.layout.write(&adapter.root);
            adapter.sidebar = None;
            adapter.show_sidebar(window);
        }
        return;
    }
    if id == "ui:open-in-new-tab" {
        if adapter.layout.tabs_plugin {
            let dest_id = thread_more(&target)
                .map(|(room, _)| room)
                .unwrap_or(target.as_str());
            let dest = super::tabs::TabManager::destination_from_id(&adapter.app, dest_id);
            adapter.open_background_tab(window, dest);
        }
        return;
    }
    if id == "ui:relay" {
        let voice = &adapter.app.state.voice;
        if let Some((room, user)) = voice_target(&target)
            && voice.room.as_deref() == Some(room)
            && let Some(p) = voice
                .participants
                .iter()
                .find(|p| p.id == user && !p.local && p.connected)
            && let Ok(person) = p.person.parse::<u64>()
            && adapter.layout.media_fx.call.echo
            && voice.media.session != 0
        {
            if voice.media.relay == person {
                let cmd = voice::Command::Media(
                    voice.media.session,
                    yapfast_core::media_fx::Action::Relay(0),
                );
                adapter.action(window, Action::Voice(cmd));
            } else {
                let fx = window.global::<yapfast_ui::Media>();
                fx.set_speaker(p.user.clone().into());
                fx.set_candidate(p.person.clone().into());
            }
        }
        return;
    }
    if id == "ui:add-stream" {
        let user = voice_target(&target)
            .map(|(_, user)| user.to_owned())
            .unwrap_or(target);
        super::callbacks::add_stream(adapter, window, &user);
        return;
    }
    // Someone's menu in a voice channel acts on them in its server.
    let in_voice = voice_target(&target).map(|(room, user)| (room.to_owned(), user.to_owned()));
    let target = match &in_voice {
        Some((_, user)) => user.clone(),
        None => target,
    };
    let target = match target.strip_prefix(BELL) {
        Some(place) => place.to_owned(),
        None => target,
    };
    let target = match target.strip_prefix(CHANNEL_HEADER) {
        Some(room) => room.to_owned(),
        None => target,
    };
    let (target, location) = match thread_more(&target) {
        Some((room, location)) => (room.to_owned(), location),
        None => (target, "Context Menu"),
    };
    let notify = Notify::of(adapter, &target);
    let change = |change| Action::ChangeNotifications {
        place: target.clone(),
        change,
    };
    if let Some(chosen) = notify.and_then(|notify| notify.change(id)) {
        adapter.action(window, change(chosen));
        return;
    }
    let target = target
        .strip_prefix(HEADER)
        .map(str::to_owned)
        .unwrap_or(target);
    let server = adapter
        .app
        .state
        .servers
        .iter()
        .any(|server| server.id == target);
    if server && let Some(change) = server_change(&adapter.app, &target, id) {
        adapter.action(
            window,
            Action::ChangeNotifications {
                place: target,
                change,
            },
        );
        return;
    }
    let (room, user) = subjects(&adapter.app.state, &target, person);
    // A member's choices act in the server of the channel they're in, or
    // of the settings listing them.
    #[cfg(feature = "discord")]
    let listed = adapter.app.member_place(&target).map(str::to_owned);
    #[cfg(not(feature = "discord"))]
    let listed = None;
    let place = in_voice
        .map(|(room, _)| room)
        .or(listed)
        .or_else(|| adapter.app.state.selected.clone());
    let me = adapter.app.state.discord_user.as_deref() == Some(target.as_str());
    let voice = |change| {
        place.clone().map(|place| Action::ChangeMember {
            place,
            user: target.clone(),
            change,
        })
    };
    if let Some(to) = id.strip_prefix(MOVE_TO) {
        // This account moves by joining there.
        let action = if me {
            Some(Action::RequestJoinVoice(to.to_owned()))
        } else {
            voice(MemberChange::Move(Some(to.to_owned())))
        };
        if let Some(action) = action {
            adapter.action(window, action);
        }
        return;
    }
    if let (Some(role), Some(add), Some(place)) = (id.strip_prefix(ROLE), ticked, place.clone()) {
        let change = MemberChange::Role {
            role: role.to_owned(),
            add,
        };
        adapter.action(
            window,
            Action::ChangeMember {
                place,
                user: target,
                change,
            },
        );
        return;
    }
    if let (Some(server), Some(user)) = (id.strip_prefix(INVITE_TO), user.clone()) {
        let server = server.to_owned();
        adapter.action(window, Action::InviteToServer { user, server });
        return;
    }
    if let (Some(command), Some(user)) = (id.strip_prefix(APP), user.clone()) {
        let command = command.to_owned();
        adapter.action(
            window,
            Action::RunAppCommand {
                command,
                target: Some(user),
            },
        );
        return;
    }
    if let Some(muting) = MUTE_TIMES.into_iter().find(|&muting| mute_id(muting) == id) {
        if let Some(room) = room {
            adapter.action(window, Action::MuteDm { room, muting });
        }
        return;
    }
    let Some(choice) = CHOICES.into_iter().find(|&choice| choice_id(choice) == id) else {
        return;
    };
    let ask = |ask| user.clone().map(|user| Action::AskPerson { user, ask });
    let change = |change| {
        user.clone()
            .map(|user| Action::ChangeRelationship { user, change })
    };
    let ask_member = |ask| {
        place.clone().map(|place| Action::AskMember {
            place,
            user: target.clone(),
            ask,
        })
    };
    let action = match choice {
        MenuChoice::MarkRead => Some(Action::MarkRead(target)),
        MenuChoice::JoinVoice => Some(Action::RequestJoinVoice(target)),
        MenuChoice::OpenChat => Some(Action::OpenChat(target)),
        MenuChoice::Call if person => ask(PersonAsk::Call),
        MenuChoice::Call => room.map(Action::RequestJoinVoice),
        // Discord's Profile opens the full modal, not the popout.
        MenuChoice::Profile if person => Some(Action::ShowProfile {
            user: target,
            large: true,
        }),
        MenuChoice::Profile => Some(Action::ShowDmProfile(target)),
        MenuChoice::Message => Some(Action::MessagePerson(target)),
        MenuChoice::AddFriend | MenuChoice::AcceptFriend => user.map(Action::Befriend),
        MenuChoice::CancelFriendRequest => user.map(Action::RemoveFriendRequest),
        MenuChoice::Pin | MenuChoice::Unpin => room.map(|room| Action::Pin {
            room,
            pinned: choice == MenuChoice::Pin,
        }),
        MenuChoice::AddNote => ask(PersonAsk::Note),
        MenuChoice::AddNickname | MenuChoice::EditNickname => ask(PersonAsk::Nickname),
        MenuChoice::CloseDm => room.map(Action::CloseDm),
        MenuChoice::LeaveGroup => room.map(Action::AskLeaveGroup),
        MenuChoice::Unfriend => ask(PersonAsk::Unfriend),
        MenuChoice::Block => ask(PersonAsk::Block),
        MenuChoice::Ignore => change(RelationshipChange::Ignore),
        MenuChoice::Unignore => change(RelationshipChange::Unignore),
        MenuChoice::Unblock => change(RelationshipChange::Unblock),
        // Its times are its submenu's.
        MenuChoice::Mute => None,
        MenuChoice::Unmute => room.map(|room| Action::MuteDm {
            room,
            muting: Muting::Off,
        }),
        MenuChoice::CopyLink => {
            window.invoke_copy_text(network_link(&target).into());
            None
        }
        MenuChoice::CopyId => {
            window.invoke_copy_text(network_id(&target).into());
            None
        }
        MenuChoice::CopyUsername => {
            let (username, _) = user_handle_and_name(adapter, &target, place.as_deref());
            window.invoke_copy_text(username.into());
            None
        }
        MenuChoice::CopyDisplayName => {
            let (_, display_name) = user_handle_and_name(adapter, &target, place.as_deref());
            window.invoke_copy_text(display_name.into());
            None
        }
        MenuChoice::Mention => {
            adapter.action(window, Action::MentionPerson(target));
            let end = adapter.app.state.draft().len();
            window.invoke_place_composer_caret(i32::try_from(end).unwrap_or(i32::MAX));
            window.invoke_focus_composer();
            None
        }
        MenuChoice::ServerNickname => ask_member(PersonAsk::ServerNickname),
        MenuChoice::Timeout => ask_member(PersonAsk::Timeout),
        MenuChoice::Kick => ask_member(PersonAsk::Kick),
        MenuChoice::Ban => ask_member(PersonAsk::Ban),
        MenuChoice::TransferOwnership => {
            Some(Action::Ownership(OwnershipInput::Transfer(target.clone())))
        }
        MenuChoice::RemoveTimeout => place.clone().map(|place| Action::ChangeMember {
            place,
            user: target.clone(),
            change: MemberChange::Timeout {
                until_ms: None,
                reason: String::new(),
            },
        }),
        // Its roles are its submenu's, as are the servers to invite to and
        // the channels to move to.
        MenuChoice::Roles | MenuChoice::InviteToServer | MenuChoice::MoveTo | MenuChoice::Apps => {
            None
        }
        MenuChoice::LocalMute => {
            if let Some(muted) = ticked {
                yapfast_core::volume::mute(&target, muted);
                let status = adapter.app.state.voice.media;
                if muted && status.relay != 0 && target.parse::<u64>().ok() == Some(status.relay) {
                    adapter.action(
                        window,
                        Action::Voice(voice::Command::Media(
                            status.session,
                            yapfast_core::media_fx::Action::Relay(0),
                        )),
                    );
                }
                let people = &mut adapter.layout.muted_people;
                if muted {
                    people.insert(target.clone());
                } else {
                    people.remove(&target);
                }
                adapter.layout.write(&adapter.root);
                adapter.sidebar = None;
                adapter.show_sidebar(window);
                adapter.show_voice(window);
                adapter.sync_overlay(window);
            }
            None
        }
        MenuChoice::SoundboardMute => {
            if let Some(muted) = ticked {
                yapfast_core::volume::mute_soundboard(&target, muted);
                let people = &mut adapter.layout.soundboard_muted_people;
                if muted {
                    people.insert(target.clone());
                } else {
                    people.remove(&target);
                }
                adapter.layout.write(&adapter.root);
            }
            None
        }
        MenuChoice::SelfMute => ticked.map(|muted| Action::Voice(voice::Command::Mute(muted))),
        MenuChoice::SelfDeafen => {
            ticked.map(|deafened| Action::Voice(voice::Command::Deafen(deafened)))
        }
        MenuChoice::ServerMute => ticked.and_then(|mute| voice(MemberChange::ServerMute(mute))),
        MenuChoice::ServerDeafen => ticked.and_then(|deaf| voice(MemberChange::ServerDeafen(deaf))),
        MenuChoice::Disconnect => voice(MemberChange::Move(None)),
        // Notify's choices, above.
        MenuChoice::ChannelMute | MenuChoice::ChannelNotifications => None,
        MenuChoice::Invite => Some(Action::OpenInvite(target)),
        MenuChoice::PinChannel | MenuChoice::UnpinChannel => Some(Action::PinChannel {
            room: target,
            pinned: choice == MenuChoice::PinChannel,
        }),
        MenuChoice::AddToChannelList | MenuChoice::RemoveFromChannelList => {
            Some(Action::FollowChannel {
                room: target,
                follow: choice == MenuChoice::AddToChannelList,
            })
        }
        // The channel's category goes, with every channel it lists.
        MenuChoice::UnfollowCategory => {
            adapter
                .app
                .category_of(&target)
                .map(|category| Action::FollowChannel {
                    room: category,
                    follow: false,
                })
        }
        MenuChoice::ShowAllChannels => ticked.map(|show| Action::ShowAllChannels {
            server: target,
            show,
        }),
        MenuChoice::CreateChannel => Some(Action::NewChannel {
            place: target,
            kind: ChannelKind::Text,
        }),
        MenuChoice::CreateCategory => Some(Action::NewChannel {
            place: target,
            kind: ChannelKind::Category,
        }),
        MenuChoice::EditChannel => Some(Action::OpenChannelSettings(target)),
        MenuChoice::DuplicateChannel => Some(Action::AskChannel(ChannelAsk::Duplicate(target))),
        MenuChoice::DeleteChannel => Some(Action::AskChannel(ChannelAsk::Delete(target))),
        MenuChoice::LeaveServer => Some(Action::AskLeaveServer(target)),
        MenuChoice::JoinThread | MenuChoice::LeaveThread => Some(Action::JoinThread {
            room: target,
            join: choice == MenuChoice::JoinThread,
            location,
        }),
        // From a server's menu, or one's own in its member list.
        MenuChoice::EditServerProfile => {
            if person {
                place.clone().map(Action::EditServerProfile)
            } else {
                Some(Action::EditServerProfile(target))
            }
        }
        MenuChoice::ServerSettings => Some(Action::OpenServerSettings(target)),
        MenuChoice::AutoTranslate => {
            adapter.sync_privacy_session(window);
            if adapter.translation_session.is_none() {
                return;
            }
            let enabling = !adapter.app.state.auto_translate_rooms.contains(&target);
            if enabling && !adapter.layout.translator_external_consent {
                adapter.pending_auto_translate_room = Some(target);
                window.set_translate_consent_open(true);
                return;
            }
            Some(Action::ToggleAutoTranslateRoom(target))
        }
        MenuChoice::ExportChat => Some(Action::ExportChat(target)),
        // A server's notifications change above; their rows are submenus.
        MenuChoice::MuteServer
        | MenuChoice::UnmuteServer
        | MenuChoice::ServerNotifications
        | MenuChoice::HideMuted => None,
    };
    let Some(action) = action else {
        return;
    };
    let pins = matches!(action, Action::Pin { .. } | Action::CloseDm(_));
    let auto_translate = matches!(action, Action::ToggleAutoTranslateRoom(_));
    if let Action::Voice(ref command) = action {
        adapter.remember_voice_command(window, command);
    }
    adapter.action(window, action);
    if pins {
        adapter.layout.pinned = adapter.app.state.pinned.clone();
        adapter.layout.write(&adapter.root);
    }
    if auto_translate {
        adapter.persist_translation_rooms();
    }
}

/// The change to a Discord server's notification settings a choice from
/// its menu makes: a mute, a level or a switch, each switch the opposite of
/// what Discord last said.
pub(super) fn server_change(
    app: &Application,
    server: &str,
    id: &str,
) -> Option<NotificationChange> {
    if let Some(muting) = MUTE_TIMES.into_iter().find(|&muting| mute_id(muting) == id) {
        return Some(NotificationChange::Mute(muting));
    }
    if let Some((_, Some(level))) = LEVELS.into_iter().find(|(level, _)| *level == id) {
        return Some(NotificationChange::Level(Some(level)));
    }
    let known = app.server_notifications(server)?;
    match id {
        SUPPRESS_EVERYONE => Some(NotificationChange::SuppressEveryone(
            !known.suppress_everyone,
        )),
        SUPPRESS_ROLES => Some(NotificationChange::SuppressRoles(!known.suppress_roles)),
        _ if id == choice_id(MenuChoice::HideMuted) => {
            Some(NotificationChange::HideMuted(!known.hide_muted))
        }
        _ if id == choice_id(MenuChoice::UnmuteServer) => {
            Some(NotificationChange::Mute(Muting::Off))
        }
        _ => None,
    }
}

const CHOICES: [MenuChoice; 70] = [
    MenuChoice::MarkRead,
    MenuChoice::JoinVoice,
    MenuChoice::OpenChat,
    MenuChoice::Profile,
    MenuChoice::Message,
    MenuChoice::AddFriend,
    MenuChoice::AcceptFriend,
    MenuChoice::CancelFriendRequest,
    MenuChoice::Pin,
    MenuChoice::Unpin,
    MenuChoice::Call,
    MenuChoice::AddNote,
    MenuChoice::AddNickname,
    MenuChoice::EditNickname,
    MenuChoice::CloseDm,
    MenuChoice::LeaveGroup,
    MenuChoice::InviteToServer,
    MenuChoice::Apps,
    MenuChoice::Unfriend,
    MenuChoice::Ignore,
    MenuChoice::Unignore,
    MenuChoice::Block,
    MenuChoice::Unblock,
    MenuChoice::Mute,
    MenuChoice::Unmute,
    MenuChoice::CopyLink,
    MenuChoice::CopyId,
    MenuChoice::CopyUsername,
    MenuChoice::CopyDisplayName,
    MenuChoice::Mention,
    MenuChoice::ServerNickname,
    MenuChoice::Roles,
    MenuChoice::Timeout,
    MenuChoice::RemoveTimeout,
    MenuChoice::Kick,
    MenuChoice::Ban,
    MenuChoice::TransferOwnership,
    MenuChoice::ChannelMute,
    MenuChoice::ChannelNotifications,
    MenuChoice::MuteServer,
    MenuChoice::UnmuteServer,
    MenuChoice::ServerNotifications,
    MenuChoice::HideMuted,
    MenuChoice::Invite,
    MenuChoice::PinChannel,
    MenuChoice::UnpinChannel,
    MenuChoice::AddToChannelList,
    MenuChoice::RemoveFromChannelList,
    MenuChoice::UnfollowCategory,
    MenuChoice::ShowAllChannels,
    MenuChoice::CreateChannel,
    MenuChoice::CreateCategory,
    MenuChoice::EditChannel,
    MenuChoice::DuplicateChannel,
    MenuChoice::DeleteChannel,
    MenuChoice::LeaveServer,
    MenuChoice::JoinThread,
    MenuChoice::LeaveThread,
    MenuChoice::EditServerProfile,
    MenuChoice::ServerSettings,
    MenuChoice::LocalMute,
    MenuChoice::SoundboardMute,
    MenuChoice::SelfMute,
    MenuChoice::SelfDeafen,
    MenuChoice::MoveTo,
    MenuChoice::ServerMute,
    MenuChoice::ServerDeafen,
    MenuChoice::Disconnect,
    MenuChoice::AutoTranslate,
    MenuChoice::ExportChat,
];

fn choice_id(choice: MenuChoice) -> &'static str {
    match choice {
        MenuChoice::MarkRead => "mark-read",
        MenuChoice::JoinVoice => "join-voice",
        MenuChoice::OpenChat => "open-chat",
        MenuChoice::Profile => "profile",
        MenuChoice::Message => "message",
        MenuChoice::AddFriend => "add-friend",
        MenuChoice::AcceptFriend => "accept-friend",
        MenuChoice::CancelFriendRequest => "cancel-friend-request",
        MenuChoice::Pin => "pin",
        MenuChoice::Unpin => "unpin",
        MenuChoice::Call => "call",
        MenuChoice::AddNote => "add-note",
        MenuChoice::AddNickname => "add-nickname",
        MenuChoice::EditNickname => "edit-nickname",
        MenuChoice::CloseDm => "close-dm",
        MenuChoice::LeaveGroup => "leave-group",
        MenuChoice::InviteToServer => "invite-to-server",
        MenuChoice::Apps => "apps",
        MenuChoice::Unfriend => "unfriend",
        MenuChoice::Ignore => "ignore",
        MenuChoice::Unignore => "unignore",
        MenuChoice::Block => "block",
        MenuChoice::Unblock => "unblock",
        MenuChoice::Mute => "mute",
        MenuChoice::Unmute => "unmute",
        MenuChoice::CopyLink => "copy-link",
        MenuChoice::CopyId => "copy-id",
        MenuChoice::CopyUsername => "copy-username",
        MenuChoice::CopyDisplayName => "copy-display-name",
        MenuChoice::Mention => "mention",
        MenuChoice::ServerNickname => "server-nickname",
        MenuChoice::Roles => "roles",
        MenuChoice::Timeout => "timeout",
        MenuChoice::RemoveTimeout => "remove-timeout",
        MenuChoice::Kick => "kick",
        MenuChoice::Ban => "ban",
        MenuChoice::TransferOwnership => "transfer-ownership",
        MenuChoice::ChannelMute => "channel-mute",
        MenuChoice::ChannelNotifications => "channel-notifications",
        MenuChoice::MuteServer => "mute-server",
        MenuChoice::UnmuteServer => "unmute-server",
        MenuChoice::ServerNotifications => "server-notifications",
        MenuChoice::HideMuted => "hide-muted",
        MenuChoice::Invite => "invite",
        MenuChoice::PinChannel => "pin-channel",
        MenuChoice::UnpinChannel => "unpin-channel",
        MenuChoice::AddToChannelList => "add-to-channel-list",
        MenuChoice::RemoveFromChannelList => "remove-from-channel-list",
        MenuChoice::UnfollowCategory => "unfollow-category",
        MenuChoice::ShowAllChannels => "show-all-channels",
        MenuChoice::CreateChannel => "create-channel",
        MenuChoice::CreateCategory => "create-category",
        MenuChoice::EditChannel => "edit-channel",
        MenuChoice::DuplicateChannel => "duplicate-channel",
        MenuChoice::DeleteChannel => "delete-channel",
        MenuChoice::LeaveServer => "leave-server",
        MenuChoice::JoinThread => "join-thread",
        MenuChoice::LeaveThread => "leave-thread",
        MenuChoice::EditServerProfile => "edit-server-profile",
        MenuChoice::ServerSettings => "server-settings",
        MenuChoice::LocalMute => "local-mute",
        MenuChoice::SoundboardMute => "soundboard-mute",
        MenuChoice::SelfMute => "self-mute",
        MenuChoice::SelfDeafen => "self-deafen",
        MenuChoice::MoveTo => "move-to",
        MenuChoice::ServerMute => "server-mute",
        MenuChoice::ServerDeafen => "server-deafen",
        MenuChoice::Disconnect => "disconnect",
        MenuChoice::AutoTranslate => "auto-translate",
        MenuChoice::ExportChat => "export-chat",
    }
}

/// The conversation and the person a menu is about: a person's one-to-one
/// DM, or a DM's other person.
fn subjects(state: &AppState, target: &str, person: bool) -> (Option<String>, Option<String>) {
    if person {
        let room = state
            .rooms
            .iter()
            .find(|room| room.direct && room.person.as_deref() == Some(target))
            .map(|room| room.id.clone());
        (room, Some(target.to_owned()))
    } else {
        let user = state
            .rooms
            .iter()
            .find(|room| room.id == target)
            .and_then(|room| room.person.clone());
        (Some(target.to_owned()), user)
    }
}

fn mute_id(muting: Muting) -> String {
    match muting {
        Muting::Minutes(minutes) => format!("mute-{minutes}"),
        Muting::Always => "mute-always".into(),
        Muting::Off => "unmute".into(),
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[test]
    fn a_members_menu_follows_discords_order() {
        let mut choices = vec![
            MenuChoice::CopyId,
            MenuChoice::Block,
            MenuChoice::Roles,
            MenuChoice::AddFriend,
            MenuChoice::AddNote,
            MenuChoice::Message,
            MenuChoice::Profile,
            MenuChoice::Mention,
            MenuChoice::Ignore,
            MenuChoice::InviteToServer,
            MenuChoice::Apps,
        ];
        discord_order(&mut choices);
        assert_eq!(
            choices,
            [
                MenuChoice::Profile,
                MenuChoice::Mention,
                MenuChoice::Message,
                MenuChoice::AddNote,
                MenuChoice::Apps,
                MenuChoice::InviteToServer,
                MenuChoice::AddFriend,
                MenuChoice::Ignore,
                MenuChoice::Block,
                MenuChoice::Roles,
                MenuChoice::CopyId,
            ]
        );
    }

    #[test]
    fn a_menu_without_a_member_gets_no_apps() {
        let mut choices = vec![MenuChoice::CopyId, MenuChoice::Profile];
        discord_order(&mut choices);
        assert_eq!(choices, [MenuChoice::Profile, MenuChoice::CopyId]);
    }

    #[test]
    fn copy_options_follow_discords_order() {
        let mut choices = vec![
            MenuChoice::CopyId,
            MenuChoice::CopyDisplayName,
            MenuChoice::Profile,
            MenuChoice::CopyUsername,
            MenuChoice::CopyLink,
        ];
        discord_order(&mut choices);
        assert_eq!(
            choices,
            [
                MenuChoice::Profile,
                MenuChoice::CopyLink,
                MenuChoice::CopyUsername,
                MenuChoice::CopyDisplayName,
                MenuChoice::CopyId,
            ]
        );
    }
}
