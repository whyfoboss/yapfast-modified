//! Commands for Discord, the work they started that finished, and live
//! events, carried out on the channels.

use super::{
    render::{
        chat_member, mention_groups, notification, publish, send_topic, sent_id, system_body,
    },
    *,
};
use crate::{
    chat::{EditHistoryData, ForwardFailure, HistoricalVersion, VersionLabel},
    export::{
        ExportAttachment, ExportEmbed, ExportEmbedField, ExportMessage, ExportPoll,
        ExportPollAnswer, ExportReply,
    },
};
use yapfast_discord::server_settings::GuildSettings as DiscordSettings;

/// Why a Discord command fails for a room that isn't Discord's.
pub(super) const NOT_DISCORD: &str = "That isn't a Discord room.";

/// Carries out a command [`Command::route`] sends to Discord. Opening any
/// room closes the open Discord channel. Without Discord, the error says
/// why, and Discord commands fail with it.
pub fn command(
    command: Command,
    discord: Result<&Discord, &str>,
    channels: &mut Channels,
    done: &UnboundedSender<Done>,
    events: &UnboundedSender<Event>,
) {
    if matches!(command, Command::Open(_) | Command::CloseRoom) {
        channels.close();
    }
    if let Command::Discord(DiscordCommand::EditHistory {
        room,
        item,
        request,
    }) = &command
    {
        handle_edit_history(room, item, *request, discord, channels, events);
        return;
    }
    if let Command::Discord(DiscordCommand::ExportHistory {
        room,
        request,
        include_logger,
    }) = &command
    {
        handle_export_history(room, *request, *include_logger, discord, channels, events);
        return;
    }
    if let Command::Discord(DiscordCommand::CancelExport) = &command {
        channels.cancel_export();
        return;
    }
    if let Command::Discord(DiscordCommand::MemberRange { room, start, end }) = &command {
        if let (Ok(discord), Some((guild, channel))) = (discord, discord::parse_room(room))
            && guild != discord::DM_GUILD
        {
            discord.member_range(guild, channel, *start, *end);
        }
        return;
    }
    if let Command::Discord(DiscordCommand::ClearMessageLog) = &command {
        let evicted = channels.logger.clear();
        apply_logger_invalidations(channels, &evicted, discord, done, events, true);
        return;
    }
    if let Command::Discord(DiscordCommand::SetMessageLogger(enabled)) = &command {
        let evicted = channels.logger.set_enabled(*enabled);
        apply_logger_invalidations(channels, &evicted, discord, done, events, !*enabled);
        return;
    }
    if let Command::Discord(DiscordCommand::Reconnect) = &command {
        if let Ok(discord) = discord {
            discord.reconnect();
        }
        return;
    }
    if let Command::Discord(DiscordCommand::HideDeletedMessage(item)) = &command {
        let id = item.strip_prefix("d:").unwrap_or(item);
        let inv =
            channels
                .logger
                .hide_deleted(id)
                .unwrap_or_else(|| super::logger::LoggerInvalidation {
                    channel_id: String::new(),
                    message_id: id.to_string(),
                    was_deleted: true,
                    had_history: true,
                });
        apply_logger_invalidations(channels, &[inv], discord, done, events, false);
        return;
    }
    if let Command::Discord(DiscordCommand::HideAllDeletedMessages) = &command {
        let mut evicted = channels.logger.hide_all_deleted();
        for ch in channels
            .open
            .iter()
            .chain(&channels.aside)
            .chain(&channels.recent)
        {
            for msg in ch
                .shown
                .messages
                .values()
                .chain(ch.latest.iter().flat_map(|run| run.messages.values()))
            {
                if msg.deleted {
                    evicted.push(super::logger::LoggerInvalidation {
                        channel_id: ch.channel.clone(),
                        message_id: msg.id.clone(),
                        was_deleted: true,
                        had_history: true,
                    });
                }
            }
        }
        apply_logger_invalidations(channels, &evicted, discord, done, events, false);
        return;
    }
    if let Command::Aside(room) = command {
        aside(room, discord, channels, done, events);
        return;
    }
    if let Command::SendPoll { room, poll } = command {
        send_poll(discord, room, poll, events);
        return;
    }
    if let Command::Discord(DiscordCommand::ViewPicture { room, item, url }) = command {
        match discord {
            Ok(discord) => {
                open_channel::fetch_view_image(discord, done, room, item, 0, Some(url), None, None);
            }
            Err(_) => {
                let _ = done.send(Done::Image {
                    room,
                    item,
                    index: 0,
                    picture: Err("Yapfast couldn't download this image from Discord. Try again."),
                });
            }
        }
        return;
    }
    if let Command::Discord(DiscordCommand::SavePicture { room, url, path }) = command {
        if let Ok(discord) = discord {
            open_channel::save_attachment(discord, done, room, Some(Arc::from(url)), None, path);
        } else {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let _ = done.send(Done::Saved {
                room,
                name,
                result: Err("Could not download the file from Discord. Try again."),
            });
        }
        return;
    }
    if let Command::Discord(DiscordCommand::CopyPicture { room, url }) = command {
        if let Ok(discord) = discord {
            open_channel::copy_attachment(discord, done, room, Some(url), None, None);
        } else {
            let _ = done.send(Done::Copied {
                room,
                picture: Err("Yapfast couldn't copy this picture. Save it instead."),
            });
        }
        return;
    }
    if let Command::Discord(DiscordCommand::DismissEphemeral { room, item }) = &command {
        if let (Ok(discord), Some(channel)) = (discord, channels.shown_mut(room))
            && channel.dismiss(item)
        {
            publish(channel, discord, done, events);
        }
        return;
    }
    if let Command::MarkRead { room, sync } = &command {
        if let (Ok(discord), Some((guild, channel))) = (discord, discord::parse_room(room)) {
            discord.mark_read(guild, channel, *sync);
        }
        return;
    }
    if let Command::Typing { room, typing } = &command
        && Network::of(room) == Network::Discord
    {
        let now = Instant::now();
        let again = channels
            .typed
            .as_ref()
            .is_none_or(|(typed, at)| typed != room || now.duration_since(*at) >= TYPING_AGAIN);
        if !typing {
            channels.typed = None;
        } else if again
            && let (Ok(discord), Some((_, channel))) = (discord, discord::parse_room(room))
        {
            channels.typed = Some((room.clone(), now));
            let (discord, channel) = (discord.clone(), channel.to_owned());
            tokio::spawn(async move {
                if let Err(error) = discord.typing(&channel).await {
                    tracing::debug!(%error, "could not say this account is typing");
                }
            });
        }
        return;
    }
    let Some(command) = account::command(
        command,
        discord,
        &channels.searches,
        &channels.previews,
        &channels.found_attachments,
        events,
    ) else {
        return;
    };
    let Some(command) = own_profile::command(command, discord, events) else {
        return;
    };
    let Some(command) = gifs::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::server_settings::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::roles::command(command, discord, &channels.searches, events) else {
        return;
    };
    let Some(command) = super::overwrites::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::audit_log::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::people::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::expressions::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::stickers::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::interactions::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::ownership::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::app_commands::command(command, discord, events) else {
        return;
    };
    let Some(command) = super::report::command(command, discord, events) else {
        return;
    };
    let room = match &command {
        Command::Open(room)
        | Command::Send { room, .. }
        | Command::Edit { room, .. }
        | Command::React { room, .. }
        | Command::Reactors { room, .. }
        | Command::Vote { room, .. }
        | Command::EndPoll { room, .. }
        | Command::Voters { room, .. }
        | Command::RemoveReactor { room, .. }
        | Command::Delete { room, .. }
        | Command::Pin { room, .. }
        | Command::Retry { room, .. }
        | Command::Cancel { room, .. }
        | Command::SaveAttachment { room, .. }
        | Command::CopyAttachment { room, .. }
        | Command::ViewImage { room, .. }
        | Command::VisibleMessages { room, .. }
        | Command::Earlier(room)
        | Command::Later(room)
        | Command::Around { room, .. }
        | Command::Present(room) => room.clone(),
        Command::Forward {
            room,
            item,
            target,
            note,
            silent,
        } => {
            forward(discord, room, item, target, note, *silent, events);
            return;
        }
        _ => return,
    };
    // Opening another network's room only closes the channel here.
    if Network::of(&room) != Network::Discord {
        return;
    }
    let discord = match discord {
        Ok(discord) => discord,
        Err(why) => {
            let _ = events.send(Event::RoomError {
                room: room.clone(),
                message: why.into(),
            });
            // History and reactor pages asked for say they failed, so nothing waits on them.
            match command {
                Command::Reactors {
                    room,
                    item,
                    key,
                    after,
                    limit,
                } => {
                    let _ = events.send(Event::Reactors {
                        room,
                        item,
                        key,
                        after,
                        limit,
                        result: Err(why.into()),
                    });
                }
                Command::Voters {
                    room,
                    item,
                    answer,
                    after,
                    limit,
                } => {
                    let _ = events.send(Event::Reactors {
                        room,
                        item,
                        key: answer.to_string(),
                        after,
                        limit,
                        result: Err(why.into()),
                    });
                }
                command => {
                    if let Some(direction) = direction(&command) {
                        let _ = events.send(Event::HistoryLoaded {
                            room,
                            direction,
                            history: History::Failed,
                        });
                    }
                }
            }
            return;
        }
    };
    if let Command::Open(_) = command {
        let _ = events.send(Event::MentionGroups {
            room: room.clone(),
            groups: mention_groups(discord, &room),
        });
        // The member list follows as Live::Members, unless Discord sends none.
        let (late, waiting) = (room.clone(), done.clone());
        tokio::spawn(async move {
            tokio::time::sleep(MEMBERS_WAIT).await;
            let _ = waiting.send(Done::MembersLate { room: late });
        });
        // Shown at once as it was kept. Its latest page loads again only
        // when it may have missed live events since it closed.
        if let Some(mut channel) = channels.reopen(&room) {
            discord.view(&channel.guild, Some(&channel.channel));
            if !channel.synced {
                channel.refresh(discord, done);
            }
            if channel.latest_due(discord) {
                let _ = events.send(Event::HistoryLoaded {
                    room: room.clone(),
                    direction: Direction::Kept,
                    history: channel.history(),
                });
            }
            if channel.loaded {
                publish(&mut channel, discord, done, events);
            }
            if channel.synced {
                let _ = events.send(Event::HistoryLoaded {
                    room: room.clone(),
                    direction: Direction::Latest,
                    history: channel.history(),
                });
            }
            send_topic(&mut channel, discord, events, true);
            channels.open = Some(channel);
            return;
        }
        match OpenChannel::open(discord, &room, false, done, channels.previews.clone()) {
            // The member list follows as Live::Members.
            Some(mut channel) => {
                channel.sync_logger_history(&channels.logger);
                // Shown at once as it was kept on disk, while the latest page loads.
                if channel.loaded {
                    publish(&mut channel, discord, done, events);
                }
                send_topic(&mut channel, discord, events, true);
                channels.open = Some(channel);
            }
            None => {
                let _ = events.send(Event::RoomError {
                    room,
                    message: "Could not open this Discord channel.".into(),
                });
            }
        }
        return;
    }
    // Discord ends the typing a message follows.
    if matches!(command, Command::Send { .. }) {
        channels.typed = None;
    }
    if let Command::SaveAttachment {
        room,
        item,
        index,
        path,
        fallback_url,
    } = command
    {
        let url = channels
            .find_attachment(&room, &item, index)
            .map(|a| a.url)
            .or_else(|| fallback_url.map(Arc::from));
        let source = discord::parse_room(&room).and_then(|(_, channel)| {
            sent_id(&item).map(|id| (channel.to_owned(), id.to_owned(), index))
        });
        open_channel::save_attachment(discord, done, room, url, source, path);
        return;
    }
    if channels.shown_mut(&room).is_none() {
        match command {
            Command::CopyAttachment { room, item, index } => {
                let url = channels
                    .find_attachment(&room, &item, index)
                    .map(|a| a.still_url.as_deref().unwrap_or(&a.url).to_owned());
                let source = discord::parse_room(&room).and_then(|(_, channel)| {
                    sent_id(&item).map(|id| (channel.to_owned(), id.to_owned(), index))
                });
                open_channel::copy_attachment(discord, done, room, url, source, None);
                return;
            }
            Command::ViewImage { room, item, index } => {
                let url = channels
                    .find_attachment(&room, &item, index)
                    .and_then(|a| a.view_url);
                let source = discord::parse_room(&room).and_then(|(_, channel)| {
                    sent_id(&item).map(|id| (channel.to_owned(), id.to_owned(), index))
                });
                open_channel::fetch_view_image(discord, done, room, item, index, url, source, None);
                return;
            }
            _ => {}
        }
    }
    let Some(channel) = channels.shown_mut(&room) else {
        let again = "Open this conversation again, then retry.";
        let _ = match command {
            Command::Send { room, body, .. } => events.send(Event::SendResult {
                room,
                body,
                result: Err(again),
            }),
            Command::Edit { room, item, .. } => events.send(Event::EditResult {
                room,
                item,
                result: Err(again.into()),
            }),
            Command::Reactors {
                room,
                item,
                key,
                after,
                limit,
            } => events.send(Event::Reactors {
                room,
                item,
                key,
                after,
                limit,
                result: Err(again.into()),
            }),
            Command::Voters {
                room,
                item,
                answer,
                after,
                limit,
            } => events.send(Event::Reactors {
                room,
                item,
                key: answer.to_string(),
                after,
                limit,
                result: Err(again.into()),
            }),
            command => match direction(&command) {
                Some(direction) => events.send(Event::HistoryLoaded {
                    room,
                    direction,
                    history: History::Failed,
                }),
                None => Ok(()),
            },
        };
        return;
    };
    match command {
        Command::VisibleMessages { items, at_end, .. } => {
            let moved = channel.visible(items);
            if (at_end && channel.let_go_above_view()) || moved {
                publish(channel, discord, done, events);
            }
        }
        Command::Send {
            room,
            body,
            reply,
            options,
            files,
        } => {
            let result = channel.send(discord, done, body.clone(), reply, options, files);
            publish(channel, discord, done, events);
            let _ = events.send(Event::SendResult { room, body, result });
        }
        Command::Edit { room, item, body } => {
            if let Err(error) = channel.edit(discord, done, item.clone(), body) {
                let _ = events.send(Event::EditResult {
                    room,
                    item,
                    result: Err(error.into()),
                });
            }
        }
        Command::React { item, key, .. } => channel.react(discord, done, &item, &key),
        Command::Reactors {
            item,
            key,
            after,
            limit,
            ..
        } => channel.reactors(discord, events, item, key, after, limit),
        Command::Vote { item, answers, .. } => channel.vote(discord, done, &item, answers),
        Command::EndPoll { item, .. } => channel.end_poll(discord, done, &item),
        Command::Voters {
            item,
            answer,
            after,
            limit,
            ..
        } => channel.voters(discord, events, item, answer, after, limit),
        Command::RemoveReactor {
            item, key, user, ..
        } => channel.remove_reactor(discord, done, &item, &key, user),
        Command::Delete { item, .. } => channel.delete(discord, done, &item),
        Command::Pin { item, pinned, .. } => channel.pin(discord, done, &item, pinned),
        Command::Retry { item, .. } => {
            channel.retry(discord, done, &item);
            publish(channel, discord, done, events);
        }
        Command::Cancel { room, item } => {
            if channel.cancel(&item) {
                publish(channel, discord, done, events);
            } else {
                let _ = events.send(Event::RoomError {
                    room,
                    message: "That message is still sending, so it can't be cancelled.".into(),
                });
            }
        }
        Command::CopyAttachment { item, index, .. } => channel.copy(discord, done, &item, index),
        Command::ViewImage { item, index, .. } => channel.view_image(discord, done, item, index),
        Command::Earlier(room) if !channel.earlier(discord, done) => {
            let _ = events.send(Event::HistoryLoaded {
                room,
                direction: Direction::Earlier,
                history: channel.history(),
            });
        }
        // No window shows, or it reached the newest messages kept, which
        // show with it now.
        Command::Later(room) if !channel.later(discord, done) => {
            publish(channel, discord, done, events);
            let _ = events.send(Event::HistoryLoaded {
                room,
                direction: Direction::Later,
                history: channel.history(),
            });
        }
        Command::Around { room, item } => match discord::item_order(&item) {
            Some(order) => {
                if !channel.around(discord, done, order) {
                    let _ = events.send(Event::HistoryLoaded {
                        room,
                        direction: if channel.latest_due(discord) {
                            Direction::Kept
                        } else {
                            Direction::Around
                        },
                        history: channel.history(),
                    });
                    publish(channel, discord, done, events);
                }
            }
            None => {
                let _ = events.send(Event::RoomError {
                    room: room.clone(),
                    message: crate::clock::tr(
                        "Yapfast couldn't find that message.",
                        "Сообщение не найдено.",
                    )
                    .into(),
                });
                let _ = events.send(Event::HistoryLoaded {
                    room,
                    direction: Direction::Around,
                    history: History::Failed,
                });
                publish(channel, discord, done, events);
            }
        },
        Command::Present(_) => {
            channel.present();
            if channel.loaded {
                publish(channel, discord, done, events);
            }
        }
        _ => {}
    }
}

/// Shows a thread beside the open channel, in place of any shown before,
/// or with none, stops.
fn aside(
    room: Option<String>,
    discord: Result<&Discord, &str>,
    channels: &mut Channels,
    done: &UnboundedSender<Done>,
    events: &UnboundedSender<Event>,
) {
    let shown = channels.aside.as_ref();
    if room.is_some() && room.as_ref() == shown.map(|shown| &shown.room) {
        return;
    }
    if let (Some(shown), Ok(discord)) = (shown, discord) {
        discord.beside(&shown.guild, None);
    }
    channels.close_aside();
    let (Some(room), Ok(discord)) = (room, discord) else {
        return;
    };
    // Shown at once as it was kept, while the latest page loads, unless
    // it kept up with live events since it closed.
    let channel = match channels.reopen(&room) {
        Some(mut channel) => {
            discord.beside(&channel.guild, Some(&channel.channel));
            if !channel.synced {
                channel.refresh(discord, done);
            }
            Some(channel)
        }
        None => OpenChannel::open(discord, &room, true, done, channels.previews.clone()),
    };
    let Some(mut channel) = channel else {
        let _ = events.send(Event::RoomError {
            room,
            message: "Could not open this Discord thread.".into(),
        });
        return;
    };
    channel.sync_logger_history(&channels.logger);
    if channel.loaded {
        publish(&mut channel, discord, done, events);
    }
    channels.aside = Some(channel);
}

/// Which history a command asks for, if any.
fn direction(command: &Command) -> Option<Direction> {
    match command {
        Command::Earlier(_) => Some(Direction::Earlier),
        Command::Later(_) => Some(Direction::Later),
        Command::Around { .. } => Some(Direction::Around),
        _ => None,
    }
}

/// Applies background work that finished.
pub fn finished(
    finished: Done,
    discord: Option<&Discord>,
    channels: &mut Channels,
    done: &UnboundedSender<Done>,
    events: &UnboundedSender<Event>,
) {
    let room = match &finished {
        Done::History { room, .. }
        | Done::Original { room, .. }
        | Done::Sent { room, .. }
        | Done::Edited { room, .. }
        | Done::Deleted { room, .. }
        | Done::Pinned { room, .. }
        | Done::Picture { room, .. }
        | Done::Image { room, .. }
        | Done::Saved { room, .. }
        | Done::Copied { room, .. }
        | Done::Failed { room, .. } => room.clone(),
        Done::Typing { room } => {
            channels.typing_changed(room, events);
            return;
        }
        // The application keeps a list that came; otherwise this says why there's none.
        Done::MembersLate { room } => {
            if channels.is_open(room) {
                let _ = events.send(Event::Members {
                    room: room.clone(),
                    members: Err("Discord didn't send this channel's member list."),
                });
            }
            return;
        }
    };
    // The channel on screen it's for: the open one or the thread beside it.
    let shown = channels.is_open(&room).then(|| room.clone());
    // Closed channels kept lately take what finished too.
    let (channel, logger) = channels.get_mut_with_logger(&room);
    let mut changed = false;
    let mut history_loaded = None;
    let mut logger_evicted = Vec::new();
    match (finished, channel) {
        (Done::Edited { item, result, .. }, channel) => {
            let result = match result {
                Ok(message) => {
                    if let Some(channel) = channel {
                        logger_evicted = channel.edited_with_invalidations(message, Some(logger));
                        changed = true;
                    }
                    Ok(())
                }
                Err(error) => Err(error),
            };
            let _ = events.send(Event::EditResult { room, item, result });
        }
        (Done::Saved { name, result, .. }, _) => {
            let _ = events.send(Event::Saved { room, name, result });
        }
        (Done::Copied { picture, .. }, _) => {
            let _ = events.send(Event::Copied(picture));
        }
        (
            Done::Image {
                item,
                index,
                picture,
                ..
            },
            _,
        ) => {
            let _ = events.send(Event::Image {
                room,
                item,
                index,
                picture,
            });
        }
        (
            Done::History {
                epoch,
                load,
                generation,
                result,
                ..
            },
            channel,
        ) => {
            let mut direction = match load {
                Load::Latest => Direction::Latest,
                Load::Earlier => Direction::Earlier,
                Load::Later => Direction::Later,
                Load::Around(_) => Direction::Around,
            };
            let history = match (result, channel) {
                (_, Some(channel)) if epoch != channel.page_epoch => None,
                // Drop old window pages. The latest page still updates the present cache.
                (_, Some(channel)) if load != Load::Latest && generation != channel.generation => {
                    None
                }
                (Ok(page), Some(channel)) => {
                    let detached = channel.detached();
                    channel.loaded(load, page);
                    changed = true;
                    // The latest page reached the window, which shows with
                    // the newest messages now, as when a later page does.
                    if detached && !channel.detached() && load == Load::Latest {
                        direction = Direction::Later;
                    }
                    Some(channel.history())
                }
                (Ok(_), None) => Some(History::Failed),
                (Err(error), channel) => {
                    if let Some(channel) = channel {
                        match load {
                            Load::Latest => {}
                            Load::Earlier => channel.loading_earlier = false,
                            Load::Later => channel.loading_later = false,
                            // What showed shows on.
                            Load::Around(_) => {
                                channel.around_failed();
                                changed = true;
                            }
                        }
                    }
                    let _ = events.send(Event::RoomError {
                        room: room.clone(),
                        message: error,
                    });
                    Some(History::Failed)
                }
            };
            history_loaded = history.map(|history| (room, direction, history));
        }
        (_, None) => {}
        (Done::Sent { nonce, result, .. }, Some(channel)) => {
            if let Some(refusal) = channel.sent(&nonce, result) {
                let _ = events.send(Event::SendRefused {
                    room,
                    body: refusal.body,
                    files: refusal.files,
                    reason: refusal.reason,
                    code: refusal.code,
                });
            }
            changed = true;
        }
        (Done::Deleted { id, result, .. }, Some(channel)) => match result {
            Ok(()) => {
                logger_evicted = channel.deleted_with_invalidations(&id, Some(logger));
                changed = true;
            }
            Err(error) => {
                let _ = events.send(Event::RoomError {
                    room,
                    message: error,
                });
            }
        },
        (
            Done::Pinned {
                id, pinned, result, ..
            },
            Some(channel),
        ) => match result {
            Ok(()) => {
                channel.pinned(&id, pinned);
                changed = true;
            }
            Err(error) => {
                let _ = events.send(Event::RoomError {
                    room,
                    message: error,
                });
            }
        },
        (Done::Original { id, result, .. }, Some(channel)) => {
            channel.original(&id, result);
            changed = true;
        }
        (Done::Picture { url, picture, .. }, Some(channel)) => {
            channel.picture(url, picture);
            changed = true;
        }
        (Done::Failed { message, .. }, Some(_)) => {
            let _ = events.send(Event::RoomError { room, message });
        }
        // Handled above.
        (Done::Typing { .. } | Done::MembersLate { .. }, Some(_)) => {}
    }
    // A page is said to have come once it's published, so the timeline has
    // it, but a window before it: until then the timeline stays as it was.
    let say = |(room, direction, history)| {
        let _ = events.send(Event::HistoryLoaded {
            room,
            direction,
            history,
        });
    };
    let (window, page) = match history_loaded {
        Some(loaded @ (_, Direction::Around, _)) => (Some(loaded), None),
        loaded => (None, loaded),
    };
    window.map(say);
    if changed
        && let Some(shown) = shown
        && let (Some(discord), Some(channel)) = (discord, channels.shown_mut(&shown))
    {
        publish(channel, discord, done, events);
    }
    if !logger_evicted.is_empty() {
        apply_logger_invalidations(
            channels,
            &logger_evicted,
            discord.ok_or(""),
            done,
            events,
            false,
        );
    }
    page.map(say);
}

/// Applies a gateway event to the open channel and those kept. Missed
/// events reload the open one; the others load again when next opened.
pub fn live(
    event: Result<Live, RecvError>,
    discord: &Discord,
    channels: &mut Channels,
    done: &UnboundedSender<Done>,
    events: &UnboundedSender<Event>,
) {
    let event = match event.map(|live| super::interactions::live(live, events)) {
        Ok(Some(live)) => Ok(live),
        Ok(None) => return,
        Err(missed) => Err(missed),
    };
    if let Ok(Live::ActivityFeedStale { refresh_after_ms }) = &event {
        let wait = discord.activity_feed_stale_wait(*refresh_after_ms);
        let events = events.clone();
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            let _ = events.send(Event::ActivityFeedDue);
        });
        return;
    }
    if let Ok(Live::FavoriteGifs(favorites)) = &event {
        let _ = events.send(Event::FavoriteGifs(Ok(gifs::favorites(favorites))));
        tokio::spawn(yapfast_discord::service::keep_favorite_gifs(
            favorites.clone(),
        ));
        return;
    }
    if let Ok(Live::MfaRequired {
        id,
        methods,
        account_request,
    }) = &event
    {
        let methods = methods
            .iter()
            .map(|&method| super::server_settings::method(method))
            .collect();
        let _ = events.send(match account_request {
            Some(request) => Event::AccountMfaRequired {
                request: *request,
                id: *id,
                methods,
            },
            None => Event::MfaRequired { id: *id, methods },
        });
        return;
    }
    if let Ok(Live::ServerSettings { guild, settings }) = &event {
        let _ = events.send(Event::ServerSettingsChanged {
            server: discord::server_id(guild),
            settings: Box::new(super::server_settings::guild_settings(
                DiscordSettings::clone(settings),
            )),
        });
        return;
    }
    if let Ok(Live::ServerRole { guild, role }) = &event {
        let _ = events.send(Event::ServerRoleChanged {
            server: discord::server_id(guild),
            role: Box::new(super::roles::detail((**role).clone(), 0)),
        });
        return;
    }
    if let Ok(Live::ServerBan { guild, ban, banned }) = &event {
        let _ = events.send(Event::ServerBan {
            server: discord::server_id(guild),
            ban: Box::new(super::server_settings::ban((**ban).clone())),
            banned: *banned,
        });
        return;
    }
    if let Ok(Live::ServerStickers { guild, stickers }) = &event {
        let _ = events.send(Event::ServerStickers {
            server: discord::server_id(guild),
            stickers: stickers
                .iter()
                .cloned()
                .map(super::expressions::server_sticker)
                .collect(),
        });
        return;
    }
    if let Ok(Live::ServerRoleDeleted { guild, role }) = &event {
        let _ = events.send(Event::ServerRoleDeleted {
            server: discord::server_id(guild),
            role: role.clone(),
        });
        return;
    }
    if let Ok(Live::PlacesUsed(places)) = &event {
        let places = account::places_used(places.clone());
        let _ = events.send(Event::PlacesUsed(Ok(places)));
        return;
    }
    if let Ok(Live::Emojis(emojis)) = &event {
        let _ = events.send(Event::DiscordEmojis(account::emojis(emojis.clone())));
        return;
    }
    if let Ok(Live::Presence { user, presence }) = &event {
        let _ = events.send(Event::Presence {
            user: user.clone(),
            presence: discord::presence(presence.presence),
            activity: presence.activity.clone(),
            activities: presence.activities.clone(),
        });
        return;
    }
    if let Ok(Live::Notify { guild, message }) = &event {
        let _ = events.send(Event::Notify(notification(
            discord,
            guild.as_deref(),
            message,
        )));
        return;
    }
    if let Ok(Live::Typing {
        guild,
        channel,
        user,
        name,
    }) = &event
    {
        // Nobody blocked is seen typing.
        if discord.snapshots().borrow().blocked.contains(user) {
            return;
        }
        let room = discord::room_id(
            guild.as_deref().unwrap_or(yapfast_discord::ready::PRIVATE),
            channel,
        );
        let color = guild.as_deref().and_then(|guild_id| {
            let snapshots = discord.snapshots();
            let snapshot = snapshots.borrow();
            snapshot
                .servers
                .iter()
                .find(|server| server.id == guild_id)
                .and_then(|server| discord.color(server, user))
        });
        channels
            .typing
            .entry(room.clone())
            .or_default()
            .insert(user.clone(), (name.clone(), color, Instant::now() + TYPING));
        channels.typing_changed(&room, events);
        let done = done.clone();
        tokio::spawn(async move {
            tokio::time::sleep(TYPING).await;
            let _ = done.send(Done::Typing { room });
        });
        return;
    }
    // A message ends its author's typing.
    if let Ok(Live::Created(message)) = &event {
        let room = channels
            .typing
            .keys()
            .find(|room| {
                discord::parse_room(room).is_some_and(|(_, channel)| channel == message.channel_id)
            })
            .cloned();
        if let Some(room) = room
            && let Some(typing) = channels.typing.get_mut(&room)
            && typing.remove(&message.author_id).is_some()
        {
            channels.typing_changed(&room, events);
        }
    }
    let mut logger_evicted = match &event {
        Ok(event) => channels.follow(event),
        // Behind on live events, the kept channels load again when opened.
        Err(_) => {
            channels.missed();
            Vec::new()
        }
    };
    let Channels {
        open,
        aside,
        logger,
        ..
    } = channels;
    // The thread beside the open channel follows as it does.
    if let Some(aside) = aside.as_mut() {
        match &event {
            Ok(Live::Members { .. }) => {
                if aside.names_changed(discord) {
                    publish(aside, discord, done, events);
                }
            }
            Ok(event) => {
                let (changed, ev) = aside.live_with_logger_invalidations(event, Some(logger));
                logger_evicted.extend(ev);
                if changed {
                    publish(aside, discord, done, events);
                }
            }
            Err(_) => aside.refresh(discord, done),
        }
    }
    if let Some(channel) = open.as_mut() {
        match event {
            Ok(Live::Members {
                channel: id,
                members,
            }) => {
                if id == channel.channel || id == channel.members_of {
                    let _ = events.send(Event::Members {
                        room: channel.room.clone(),
                        members: Ok(members.into_iter().map(chat_member).collect()),
                    });
                }
                // The list taught Names its members' roles and nicknames, which
                // the messages show: their authors' colours follow.
                if channel.names_changed(discord) {
                    publish(channel, discord, done, events);
                }
            }
            Ok(event) => {
                let (changed, ev) = channel.live_with_logger_invalidations(&event, Some(logger));
                logger_evicted.extend(ev);
                if changed {
                    publish(channel, discord, done, events);
                }
            }
            Err(_) => channel.refresh(discord, done),
        }
    }
    if !logger_evicted.is_empty() {
        apply_logger_invalidations(channels, &logger_evicted, Ok(discord), done, events, false);
    }
}

fn handle_edit_history(
    room: &str,
    item: &str,
    request: u64,
    discord: Result<&Discord, &str>,
    channels: &Channels,
    events: &UnboundedSender<Event>,
) {
    let id = item.strip_prefix("d:").unwrap_or(item);
    let Some(entry) = channels
        .logger
        .get(id)
        .filter(|e| discord::parse_room(room).is_some_and(|(_, c)| c == e.channel_id))
    else {
        let _ = events.send(Event::EditHistory {
            request,
            room: room.to_owned(),
            item: item.to_owned(),
            history: None,
        });
        return;
    };
    let order: u64 = id.parse().unwrap_or_default();
    let message = channels
        .open
        .as_ref()
        .and_then(|ch| ch.message(order))
        .or_else(|| channels.aside.as_ref().and_then(|ch| ch.message(order)))
        .or_else(|| channels.recent.iter().find_map(|ch| ch.message(order)));
    let Some(current_msg) = message else {
        let _ = events.send(Event::EditHistory {
            request,
            room: room.to_owned(),
            item: item.to_owned(),
            history: None,
        });
        return;
    };
    let Ok(discord) = discord else {
        let _ = events.send(Event::EditHistory {
            request,
            room: room.to_owned(),
            item: item.to_owned(),
            history: None,
        });
        return;
    };
    let guild = discord::parse_room(room).map(|(g, _)| g);
    let snapshot = discord.snapshots().borrow().clone();
    let author = discord
        .name(
            guild.unwrap_or(yapfast_discord::ready::PRIVATE),
            &current_msg.author_id,
        )
        .unwrap_or_else(|| current_msg.author.clone());
    let color = guild
        .and_then(|g| snapshot.servers.iter().find(|s| s.id == g))
        .and_then(|s| discord.color(&s.server, &current_msg.author_id));
    let avatar = Some(discord.avatar(guild, &current_msg.author_id));

    let mut versions = Vec::new();
    // 1. Current / Latest version at the top
    versions.push(HistoricalVersion {
        content: current_msg.content.clone(),
        timestamp: current_msg.timestamp(),
        edited_at: current_msg.edited_timestamp,
        is_observed_time: false,
        truncated: false,
        label: if current_msg.deleted {
            VersionLabel::Deleted
        } else {
            VersionLabel::Current
        },
    });

    // 2. Previous versions in reverse order (newest previous first, oldest last)
    let prev_count = entry.versions.len();
    for (idx, v) in entry.versions.iter().rev().enumerate() {
        let is_earliest = idx == prev_count - 1;
        let label = if is_earliest {
            if entry.original_known {
                VersionLabel::Original
            } else {
                VersionLabel::EarliestRecorded
            }
        } else {
            VersionLabel::Previous
        };
        versions.push(HistoricalVersion {
            content: v.content.clone(),
            timestamp: v.timestamp,
            edited_at: v.edited_at,
            is_observed_time: v.is_observed_time,
            truncated: v.truncated,
            label,
        });
    }

    let history = EditHistoryData {
        room: room.to_owned(),
        item: item.to_owned(),
        author,
        author_id: current_msg.author_id.clone(),
        avatar,
        color,
        versions,
    };

    let _ = events.send(Event::EditHistory {
        request,
        room: room.to_owned(),
        item: item.to_owned(),
        history: Some(history),
    });
}

const EXPORT_PAGE_LIMIT: usize = 100;
const EXPORT_MAX_PAGES: usize = 100;
const EXPORT_PAGE_PACE: Duration = Duration::from_millis(120);
const EXPORT_PROGRESS_STEP: usize = 500;
const EXPORT_MAX_429_RETRIES: usize = 2;
const EXPORT_MAX_429_WAIT: Duration = Duration::from_secs(15);

fn snapshot_logger_histories(
    channels: &Channels,
    channel_id: &str,
) -> HashMap<String, Vec<HistoricalVersion>> {
    let mut histories = HashMap::new();
    for entry in channels.logger.entries.values() {
        if entry.channel_id != channel_id || entry.versions.is_empty() {
            continue;
        }
        let prev_count = entry.versions.len();
        let mut versions = Vec::with_capacity(prev_count);
        for (idx, v) in entry.versions.iter().rev().enumerate() {
            let is_earliest = idx == prev_count - 1;
            let label = if is_earliest {
                if entry.original_known {
                    VersionLabel::Original
                } else {
                    VersionLabel::EarliestRecorded
                }
            } else {
                VersionLabel::Previous
            };
            versions.push(HistoricalVersion {
                content: v.content.clone(),
                timestamp: v.timestamp,
                edited_at: v.edited_at,
                is_observed_time: v.is_observed_time,
                truncated: v.truncated,
                label,
            });
        }
        histories.insert(entry.message_id.clone(), versions);
    }
    histories
}

fn snapshot_retained_deleted(channels: &Channels, room: &str) -> BTreeMap<u64, Message> {
    let mut retained = BTreeMap::new();
    for ch in channels
        .open
        .iter()
        .chain(&channels.aside)
        .chain(&channels.recent)
        .filter(|ch| ch.room == room)
    {
        for (&order, msg) in ch
            .shown
            .messages
            .iter()
            .chain(ch.latest.iter().flat_map(|run| run.messages.iter()))
        {
            if msg.deleted {
                retained.entry(order).or_insert_with(|| msg.clone());
            }
        }
    }
    retained
}

fn discord_message_to_export(
    discord: &Discord,
    server: Option<&yapfast_discord::ready::Server>,
    guild: &str,
    msg: &Message,
    edit_history: Vec<HistoricalVersion>,
) -> ExportMessage {
    let author = discord
        .name(guild, &msg.author_id)
        .unwrap_or_else(|| msg.author.clone());
    let body = match &msg.system {
        Some(system) => system_body(&author, system),
        None => discord.render(server, &msg.content),
    };
    let reply = msg.reply.as_ref().map(|reply| match reply {
        DiscordReply::Message {
            author_id,
            author: fallback,
            content,
            ..
        } => ExportReply {
            author: discord
                .name(guild, author_id)
                .unwrap_or_else(|| fallback.clone()),
            body: plain_snippet(&crate::spoiler::hide(&discord.render(server, content))),
        },
        DiscordReply::Deleted => ExportReply {
            author: String::new(),
            body: "The original message was deleted.".into(),
        },
        DiscordReply::Unknown { .. } => ExportReply {
            author: String::new(),
            body: "Original message unavailable.".into(),
        },
    });
    let attachments = msg
        .attachments
        .iter()
        .map(|att| ExportAttachment {
            name: att.name.clone(),
            url: Some(
                att.link_url
                    .as_deref()
                    .unwrap_or(att.url.as_ref())
                    .to_owned(),
            ),
            kind: if att.shown == Shown::Sticker {
                "sticker".to_owned()
            } else if att.video_url.is_some() {
                "video".to_owned()
            } else if att.image {
                "image".to_owned()
            } else if att.voice_ms.is_some() {
                "voice".to_owned()
            } else {
                "file".to_owned()
            },
            size: att.size,
        })
        .collect();
    let embeds = msg
        .embeds
        .iter()
        .map(|embed| ExportEmbed {
            author: embed.author.clone().unwrap_or_default(),
            title: embed.title.clone().unwrap_or_default(),
            url: embed.url.clone().unwrap_or_default(),
            description: embed
                .description
                .as_deref()
                .map(|desc| discord.render(server, desc))
                .unwrap_or_default(),
            fields: embed
                .fields
                .iter()
                .map(|field| ExportEmbedField {
                    name: field.name.clone(),
                    value: discord.render(server, &field.value),
                })
                .collect(),
            footer: embed.footer.clone().unwrap_or_default(),
        })
        .filter(|embed| !embed.is_empty())
        .collect();
    let poll = msg.poll.as_ref().map(|poll| ExportPoll {
        question: poll.question.clone(),
        answers: poll
            .answers
            .iter()
            .map(|ans| ExportPollAnswer {
                text: ans.text.clone(),
                votes: ans.votes as u64,
            })
            .collect(),
        total_votes: poll.answers.iter().map(|ans| ans.votes as u64).sum(),
        closed: poll.finalized,
    });
    let card_texts = msg
        .components
        .iter()
        .flat_map(yapfast_discord::components::Card::texts)
        .map(|text| discord.render(server, text))
        .filter(|text| !text.trim().is_empty())
        .collect();
    let timestamp = msg.timestamp();
    let time_display = crate::clock::full_datetime(timestamp);
    ExportMessage {
        item: format!("d:{}", msg.id),
        author,
        bot: msg.bot,
        timestamp,
        time_display,
        body,
        edited: msg.edited,
        deleted: msg.deleted,
        forwarded: msg.forwarded,
        reply,
        attachments,
        embeds,
        poll,
        card_texts,
        edit_history,
    }
}

fn handle_export_history(
    room: &str,
    request: u64,
    include_logger: bool,
    discord: Result<&Discord, &str>,
    channels: &mut Channels,
    events: &UnboundedSender<Event>,
) {
    channels.cancel_export();
    let Some((guild, channel_id)) = discord::parse_room(room) else {
        let _ = events.send(Event::ExportHistoryReady {
            room: room.to_owned(),
            request,
            messages: Vec::new(),
            truncated: false,
            error: Some(NOT_DISCORD.to_owned()),
        });
        return;
    };
    let discord = match discord {
        Ok(discord) => discord,
        Err(why) => {
            let _ = events.send(Event::ExportHistoryReady {
                room: room.to_owned(),
                request,
                messages: Vec::new(),
                truncated: false,
                error: Some(why.to_owned()),
            });
            return;
        }
    };

    let histories = if include_logger {
        snapshot_logger_histories(channels, channel_id)
    } else {
        HashMap::new()
    };
    let local_deleted = if include_logger {
        snapshot_retained_deleted(channels, room)
    } else {
        BTreeMap::new()
    };
    let discord = discord.clone();
    let events = events.clone();
    let room = room.to_owned();
    let guild = guild.to_owned();
    let channel_id = channel_id.to_owned();

    let handle = tokio::spawn(async move {
        let mut by_id: BTreeMap<u64, Message> = local_deleted;
        let mut before: Option<u64> = None;
        let mut pages = 0usize;
        let mut truncated = false;
        let mut last_progress = 0usize;
        let mut fetch_error: Option<String> = None;

        while pages < EXPORT_MAX_PAGES {
            let before_str = before.map(|id| id.to_string());
            let mut attempt = 0usize;
            let page = loop {
                match discord
                    .export_history_page(
                        &guild,
                        &channel_id,
                        before_str.as_deref(),
                        EXPORT_PAGE_LIMIT,
                    )
                    .await
                {
                    Ok(page) => break Ok(page),
                    Err(err) => {
                        if let Some(wait) = yapfast_discord::api::rate_limit_wait(&err)
                            && attempt < EXPORT_MAX_429_RETRIES
                        {
                            attempt += 1;
                            tokio::time::sleep(wait.min(EXPORT_MAX_429_WAIT)).await;
                            continue;
                        }
                        break Err(err);
                    }
                }
            };
            match page {
                Ok(page) => {
                    pages += 1;
                    for msg in page.messages {
                        if msg.ephemeral || msg.flags & 64 != 0 {
                            continue;
                        }
                        by_id.entry(msg.order()).or_insert(msg);
                    }
                    if by_id.len() >= last_progress + EXPORT_PROGRESS_STEP {
                        last_progress = by_id.len();
                        let _ = events.send(Event::ExportProgress {
                            room: room.clone(),
                            request,
                            fetched: by_id.len(),
                        });
                    }
                    if page.raw_count < EXPORT_PAGE_LIMIT {
                        break;
                    }
                    let Some(next_oldest) = page.oldest_raw_id else {
                        break;
                    };
                    // Strict monotonic cursor guard prevents infinite loops on malformed pages.
                    if before.is_some_and(|prev| next_oldest >= prev) {
                        break;
                    }
                    before = Some(next_oldest);
                    if pages >= EXPORT_MAX_PAGES {
                        truncated = true;
                        break;
                    }
                    tokio::time::sleep(EXPORT_PAGE_PACE).await;
                }
                Err(err) => {
                    fetch_error = Some(err.to_string());
                    break;
                }
            }
        }

        let snapshot = discord.snapshots().borrow().clone();
        let server = snapshot
            .servers
            .iter()
            .find(|s| s.id == guild)
            .map(|s| &*s.server);
        let messages = by_id
            .values()
            .map(|msg| {
                let history = histories.get(&msg.id).cloned().unwrap_or_default();
                discord_message_to_export(&discord, server, &guild, msg, history)
            })
            .collect();
        let _ = events.send(Event::ExportHistoryReady {
            room,
            request,
            messages,
            truncated,
            error: fetch_error,
        });
    });
    channels.export_task.replace(handle.abort_handle());
}

fn apply_logger_invalidations(
    channels: &mut Channels,
    invalidations: &[super::logger::LoggerInvalidation],
    discord: Result<&Discord, &str>,
    done: &UnboundedSender<Done>,
    events: &UnboundedSender<Event>,
    clear_all_history: bool,
) {
    if invalidations.is_empty() && !clear_all_history {
        return;
    }
    if let Some(open) = channels.open.as_mut() {
        let mut changed = open.apply_invalidations(invalidations);
        if clear_all_history && !open.history_messages.is_empty() {
            for order in open.history_messages.drain() {
                open.rendered.remove(&order);
            }
            changed = true;
        }
        if changed && let Ok(discord) = discord {
            publish(open, discord, done, events);
        }
    }
    if let Some(aside) = channels.aside.as_mut() {
        let mut changed = aside.apply_invalidations(invalidations);
        if clear_all_history && !aside.history_messages.is_empty() {
            for order in aside.history_messages.drain() {
                aside.rendered.remove(&order);
            }
            changed = true;
        }
        if changed && let Ok(discord) = discord {
            publish(aside, discord, done, events);
        }
    }
    for channel in &mut channels.recent {
        channel.apply_invalidations(invalidations);
        if clear_all_history && !channel.history_messages.is_empty() {
            for order in channel.history_messages.drain() {
                channel.rendered.remove(&order);
            }
        }
    }
    let _ = events.send(Event::LogInvalidated {
        all: clear_all_history,
        items: invalidations
            .iter()
            .map(|inv| (format!("d:{}", inv.message_id), inv.was_deleted))
            .collect(),
    });
}

/// Forwards a Discord message to another Discord conversation, as Discord's
/// client does, then sends `note` there. Discord turns down a forward
/// between networks.
/// Posts a poll in a Discord conversation, as [`Event::PollPosted`] says.
fn send_poll(
    discord: Result<&Discord, &str>,
    room: String,
    poll: crate::chat::NewPoll,
    events: &UnboundedSender<Event>,
) {
    let place =
        discord::parse_room(&room).map(|(guild, channel)| [guild, channel].map(str::to_owned));
    let (discord, Some([guild, channel])) = (discord, place) else {
        let _ = events.send(Event::PollPosted {
            room,
            result: Err(NOT_DISCORD.into()),
        });
        return;
    };
    let discord = match discord {
        Ok(discord) => discord.clone(),
        Err(why) => {
            let _ = events.send(Event::PollPosted {
                room,
                result: Err(why.into()),
            });
            return;
        }
    };
    let poll = yapfast_discord::api::NewPoll {
        question: poll.question,
        answers: poll
            .answers
            .into_iter()
            .map(|answer| yapfast_discord::api::NewAnswer {
                text: answer.text,
                emoji: answer.emoji,
            })
            .collect(),
        hours: poll.hours,
        multiselect: poll.multiselect,
    };
    let events = events.clone();
    tokio::spawn(async move {
        let result = discord
            .send_poll(&guild, &channel, &poll)
            .await
            .map_err(|error| format!("Couldn't post the poll: {error}"));
        let _ = events.send(Event::PollPosted { room, result });
    });
}

fn forward(
    discord: Result<&Discord, &str>,
    room: &str,
    item: &str,
    target: &str,
    note: &Option<String>,
    silent: bool,
    events: &UnboundedSender<Event>,
) {
    let fail = |why: String| {
        let _ = events.send(Event::Forwarded {
            room: target.to_owned(),
            result: Err(ForwardFailure::Forward(why)),
        });
    };
    let discord = match discord {
        Ok(discord) => discord,
        Err(why) => return fail(why.into()),
    };
    let (Some((guild, channel)), Some((target_guild, target_channel))) =
        (discord::parse_room(room), discord::parse_room(target))
    else {
        return fail("Forwarding doesn't cross between Discord and Matrix.".into());
    };
    let Some(id) = sent_id(item) else {
        return fail("You can forward that message once it has been sent.".into());
    };
    // Checked first, so a message too long to add isn't forwarded without it.
    if note
        .as_ref()
        .is_some_and(|note| note.chars().count() > MAX_CHARS)
    {
        return fail("The message you added is over 2,000 characters.".into());
    }
    let (discord, events) = (discord.clone(), events.clone());
    let (source, place) = (
        [guild, channel, id].map(str::to_owned),
        [target_guild, target_channel].map(str::to_owned),
    );
    let (room, note) = (target.to_owned(), note.clone());
    tokio::spawn(async move {
        let [guild, channel, id] = &source;
        let [target_guild, target] = &place;
        let mut result = discord
            .forward((guild, channel, id), (target_guild, target), silent)
            .await
            .map_err(|error| {
                tracing::warn!(error = format!("{error:#}"), "could not forward a message");
                ForwardFailure::Forward(error.to_string())
            });
        if let (Ok(()), Some(note)) = (&result, note) {
            result = discord
                .send_forward_note((target_guild, target), &note, silent)
                .await
                .map_err(|error| {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "could not send a forward's note"
                    );
                    ForwardFailure::Note(error.to_string())
                });
        }
        let _ = events.send(Event::Forwarded { room, result });
    });
}
