//! The linked Discord account: its friends and requests, linking, the custom status, and what its snapshots list.

use super::{members, *};

impl Application {
    pub(super) fn open_dm_screen(&mut self, screen: DmScreen) -> Vec<Effect> {
        if self.state.dm_screen == Some(screen)
            || self.state.navigation != Navigation::DirectMessages
        {
            return vec![];
        }
        let open = self.state.dm_screen.is_some();
        self.state.dm_screen = Some(screen);
        if open { vec![] } else { self.deselect() }
    }

    pub(super) fn add_friend(&mut self, username: String) -> Vec<Effect> {
        let username = username.trim().trim_start_matches('@').to_lowercase();
        let Some(dialog) = self
            .state
            .add_friend
            .as_mut()
            .filter(|dialog| !dialog.sending)
        else {
            return vec![];
        };
        if username.is_empty() {
            return vec![];
        }
        dialog.sending = true;
        dialog.outcome = None;
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::AddFriend { username },
        ))]
    }

    pub(super) fn set_custom_status(
        &mut self,
        emoji: Option<String>,
        text: String,
        clear_after: ClearAfter,
    ) -> Vec<Effect> {
        let text = text.trim().to_owned();
        let emoji = emoji.filter(|emoji| !emoji.is_empty());
        if text.is_empty() && emoji.is_none() {
            return self.dispatch(Action::ClearCustomStatus);
        }
        let (emoji, emoji_id) = match emoji {
            Some(name) if name.contains(':') => match self.status_emoji(&name) {
                Ok(found) => (
                    Some(found.text.trim_matches(':').to_owned()),
                    Some(found.id),
                ),
                Err(error) => {
                    if let Some(editor) = &mut self.state.status_editor {
                        editor.error = Some(error.into());
                    }
                    return vec![];
                }
            },
            emoji => (emoji, None),
        };
        let status = chat::CustomStatus {
            text,
            emoji,
            emoji_id,
            expires_at_ms: clear_after.at(chrono::Local::now()),
        };
        self.save_status(Some(status))
    }

    pub(super) fn answer_request(&mut self, accept: bool) -> Vec<Effect> {
        match self.state.selected_room() {
            Some(room) if room.request && self.state.discord_online => {
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::AnswerRequest {
                        room: room.id.clone(),
                        accept,
                    },
                ))]
            }
            _ => vec![],
        }
    }

    /// Keeps the profile beside a one-to-one DM to the open DM's other
    /// person, fetching the rest of a Discord profile once per person.
    pub(super) fn show_panel_profile(&mut self) -> Vec<Effect> {
        let room = self.state.one_to_one().filter(|_| self.state.profile_panel);
        let Some((room, person)) = room.and_then(|room| Some((room, room.person.clone()?))) else {
            self.state.panel_profile = None;
            return vec![];
        };
        if self
            .state
            .panel_profile
            .as_ref()
            .is_some_and(|view| view.profile.id == person)
        {
            return vec![];
        }
        let fetch = room.network == Network::Discord && !self.state.preview;
        let (room, profile) = (room.id.clone(), dm_profile(room, person.clone()));
        self.state.panel_profile = Some(ProfileView {
            profile,
            large: false,
            loading: fetch,
            kept: false,
            note: None,
            ..Default::default()
        });
        if fetch {
            vec![Effect::Backend(Command::Discord(DiscordCommand::Profile {
                room,
                user: person,
                effect: self.state.cosmetics.effects,
                frame: false,
            }))]
        } else {
            vec![]
        }
    }

    fn should_mark_discord_read(&self, room: &chat::ChatRoom) -> bool {
        self.state.selected.as_deref() == Some(room.id.as_str())
            && self.state.room_ready
            && !self.state.detached
            && !self.focusing
            && self.seeking.is_none()
            && self.state.dm_screen.is_none()
            && self.state.browse.is_none()
            && self.manual_unread_room.as_deref() != Some(room.id.as_str())
            && (room.forum || self.state.reading && self.read_marker.is_none())
            && room.network == Network::Discord
            && (room.unread > 0 || room.mentions > 0)
    }

    /// Reading the newest messages of an unread Discord channel reads it,
    /// as Discord's client does: once they're in view with the window in
    /// front, and the "New" divider is placed, so the view isn't about to
    /// jump to it. A forum reads on showing it. Matrix rooms are read in the
    /// backend.
    pub(super) fn mark_discord_read(&mut self) -> Vec<Effect> {
        let Some(room) = self
            .state
            .selected_room()
            .filter(|room| self.should_mark_discord_read(room))
            .map(|room| room.id.clone())
        else {
            return vec![];
        };
        #[cfg(feature = "discord")]
        self.discord_index.clear_unread(&room);
        if let Some(listed) = self.state.rooms.iter_mut().find(|listed| listed.id == room) {
            let updated = Arc::make_mut(listed);
            updated.unread = 0;
            updated.mentions = 0;
            self.state.list_changes = self.state.list_changes.wrapping_add(1);
        }
        vec![Effect::Backend(Command::MarkRead {
            room,
            sync: self.state.sync_discord_reads,
        })]
    }

    pub(super) fn list_discord(&mut self) -> Vec<Effect> {
        #[allow(unused_mut)]
        let mut effects = vec![];
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            let rung: Vec<String> = self
                .discord_index
                .rooms()
                .filter(|room| room.incoming)
                .map(|room| room.id.clone())
                .collect();
            self.discord_index
                .update(snapshot, self.state.show_hidden_channels);
            // Clear unread on the conversation actively being read before
            // `show_lists` copies it into `state.rooms`, so no refresh sees a
            // transient unread flash while `MarkRead` is in flight.
            if let Some(room) = self
                .state
                .selected
                .as_deref()
                .and_then(|id| self.discord_index.rooms().find(|room| room.id == id))
                .filter(|room| self.should_mark_discord_read(room))
                .map(|room| room.id.clone())
            {
                self.discord_index.clear_unread(&room);
                effects.push(Effect::Backend(Command::MarkRead {
                    room,
                    sync: self.state.sync_discord_reads,
                }));
            }
            // A call that starts ringing this account notifies once, unless
            // it's set to Do Not Disturb.
            let silent = self.state.do_not_disturb();
            for room in self.discord_index.rooms() {
                if room.incoming
                    && !silent
                    && !rung.contains(&room.id)
                    && self.state.voice.room.as_ref() != Some(&room.id)
                {
                    let caller = room.people.first();
                    effects.push(Effect::Notify(chat::Alert {
                        room: room.id.clone(),
                        title: room.name.clone(),
                        body: match caller {
                            Some(caller) if room.person.is_none() => {
                                format!("{} is calling", caller.name)
                            }
                            _ => "Incoming call".into(),
                        },
                        picture: room
                            .avatar
                            .as_ref()
                            .and_then(|avatar| self.state.pictures.get(avatar).cloned()),
                        call: true,
                        mention: false,
                    }));
                }
            }
        }
        effects.extend(self.show_lists());
        effects.extend(self.sync_join_and_verification_after_snapshot());
        effects
    }

    /// How linking a Discord account goes, from [`Effect::LinkDiscord`].
    #[cfg(feature = "discord")]
    pub fn linking(&mut self, progress: crate::discord_link::Progress) -> Vec<Effect> {
        use crate::discord_link::Progress;
        // Linking that was stopped says nothing more.
        let Some(link) = &mut self.state.discord_link else {
            return vec![];
        };
        let adding = self.state.manage_accounts_adding && self.state.discord_linked;
        if let Progress::Verified(verified) = progress {
            return match verified.save(!adding) {
                Ok(saved) => self.linking(Progress::Linked(saved)),
                Err(error) => self.linking(Progress::Failed(format!(
                    "{} {error}",
                    crate::clock::tr(
                        "Couldn't save the account.",
                        "Не удалось сохранить аккаунт."
                    )
                ))),
            };
        }
        match progress {
            Progress::Verified(_) => unreachable!(),
            Progress::Code(address) => *link = DiscordLink::Code(address),
            Progress::Scanned(name) => *link = DiscordLink::Scanned(name),
            // The browser shows the captcha; the dialog says so and can
            // open it again.
            Progress::Captcha(page) => {
                *link = DiscordLink::Captcha(page.clone());
                return vec![Effect::OpenPage(page)];
            }
            // A code that showed expired, so a new one replaces it. Without
            // one, the service turned Yapfast away.
            Progress::Expired if *link == DiscordLink::Starting => {
                *link = DiscordLink::Failed(
                    "Discord's login service closed the connection. Try again.".into(),
                );
            }
            Progress::Expired => {
                *link = DiscordLink::Starting;
                return vec![Effect::LinkDiscord];
            }
            Progress::Failed(error) => *link = DiscordLink::Failed(error),
            Progress::Linked(saved) => {
                let relinking_active =
                    adding && self.state.discord_user.as_deref() == Some(saved.id.as_str());
                self.state.discord_link = None;
                self.state.discord_linked = true;
                self.state.manage_accounts_adding = false;
                self.state.manage_accounts_open = adding && !relinking_active;
                self.state.manage_accounts_error = None;
                if let Some(account) = self
                    .state
                    .discord_accounts
                    .iter_mut()
                    .find(|a| a.id == saved.id)
                {
                    *account = saved.clone();
                } else {
                    self.state.discord_accounts.push(saved.clone());
                }
                if adding && !relinking_active {
                    return vec![];
                }
                if relinking_active {
                    let next_gen = self.next_discord_generation.0.wrapping_add(1).max(2);
                    self.next_discord_generation.0 = next_gen;
                    self.state.switching_account = true;
                    return vec![Effect::Backend(Command::Discord(
                        DiscordCommand::SwitchAccount {
                            user_id: saved.id,
                            generation: next_gen,
                        },
                    ))];
                }
                // A running Yapfast switches or connects the account; one without Matrix
                // signs in with it.
                return if self.state.account.is_some() {
                    if self.state.discord_user.is_some() || self.discord.is_some() {
                        let next_gen = self.next_discord_generation.0.wrapping_add(1).max(2);
                        self.next_discord_generation.0 = next_gen;
                        self.state.switching_account = true;
                        vec![Effect::Backend(Command::Discord(
                            DiscordCommand::SwitchAccount {
                                user_id: saved.id,
                                generation: next_gen,
                            },
                        ))]
                    } else {
                        vec![Effect::Backend(Command::Discord(DiscordCommand::Start))]
                    }
                } else {
                    let _ = saved;
                    self.start(chat::Start::Restore)
                };
            }
        }
        vec![]
    }

    /// Sends the custom status to Discord from its dialog.
    pub(super) fn save_status(&mut self, status: Option<chat::CustomStatus>) -> Vec<Effect> {
        let Some(editor) = self
            .state
            .status_editor
            .as_mut()
            .filter(|editor| !editor.saving)
        else {
            return vec![];
        };
        editor.saving = true;
        editor.error = None;
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::SetCustomStatus(status),
        ))]
    }

    /// The custom emoji for a status, by its `:name:` or its `name:id` key,
    /// which only Nitro may use.
    pub(super) fn status_emoji(&self, name: &str) -> Result<chat::CustomEmoji, &'static str> {
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            if !snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.premium_type > 0)
            {
                return Err("A custom emoji in a status needs Discord Nitro.");
            }
            return snapshot
                .servers
                .iter()
                .flat_map(|server| server.emojis.iter())
                .find(|emoji| {
                    emoji.available
                        && (format!(":{}:", emoji.name) == name
                            || format!("{}:{}", emoji.name, emoji.id) == name)
                })
                .map(|emoji| chat::CustomEmoji {
                    text: format!(":{}:", emoji.name),
                    id: emoji.id.clone(),
                    animated: emoji.animated,
                    usable: true,
                    picture: yapfast_discord::ready::custom_emoji(
                        &emoji.id,
                        emoji.animated,
                        chat::EMOJI_PICTURE_SIZE,
                    ),
                })
                .ok_or("None of your servers has that emoji.");
        }
        let _ = name;
        Err("Discord isn't linked on this device.")
    }

    pub(super) fn change_relationship(
        &mut self,
        user: String,
        change: chat::RelationshipChange,
    ) -> Vec<Effect> {
        if self.state.discord_user.is_none() || self.state.preview {
            return vec![];
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::Relationship { user, change },
        ))]
    }

    /// Opens a dialog about a Discord user, from their DM's menu or their
    /// menu as a server member, fetching the note it shows. A server's own
    /// dialogs open through [`Self::ask_member`].
    pub(super) fn ask_person(&mut self, user: String, ask: PersonAsk) -> Vec<Effect> {
        let is_me = self.state.relation(&user) == Relation::Me;
        if self.state.discord_user.is_none()
            || self.state.preview
            || (is_me && ask != PersonAsk::Note)
            || user.starts_with('@')
        {
            return vec![];
        }
        if ask == PersonAsk::Call && self.state.skip_call_prompt {
            return self.call_person(user);
        }
        let friend = self.state.friends.iter().find(|friend| friend.id == user);
        // As their DM names them, the open channel, a friend request, or an open profile.
        let name = self
            .state
            .dm_with(&user)
            .map(|room| room.name.clone())
            .or_else(|| self.state.person(&user).map(|person| person.name))
            .or_else(|| friend.map(|friend| friend.name.clone()))
            .or_else(|| {
                self.state
                    .friend_requests
                    .iter()
                    .find(|req| req.id == user)
                    .map(|req| req.name.clone())
            })
            .or_else(|| {
                [&self.state.profile, &self.state.panel_profile]
                    .into_iter()
                    .flatten()
                    .find(|view| view.profile.id == user)
                    .map(|view| view.profile.name.clone())
            })
            .or_else(|| {
                is_me
                    .then(|| {
                        self.state
                            .account_name
                            .clone()
                            .or_else(|| {
                                (!self.state.account_settings.name.is_empty())
                                    .then(|| self.state.account_settings.name.clone())
                            })
                            .or_else(|| self.state.account_username.clone())
                    })
                    .flatten()
            });
        let Some(name) = name else {
            return vec![];
        };
        let text = match ask {
            PersonAsk::Note => None,
            PersonAsk::Nickname => match friend {
                Some(friend) => Some(friend.nickname.clone().unwrap_or_default()),
                None => return vec![],
            },
            PersonAsk::Call | PersonAsk::Unfriend | PersonAsk::Block => Some(String::new()),
            PersonAsk::ServerNickname | PersonAsk::Timeout | PersonAsk::Kick | PersonAsk::Ban => {
                return vec![];
            }
        };
        self.state.person_dialog = Some(PersonDialog {
            user: user.clone(),
            name,
            ask,
            text,
            saving: false,
            error: None,
            server: None,
            choice: 0,
        });
        if ask == PersonAsk::Note {
            vec![Effect::Backend(Command::Discord(DiscordCommand::Note {
                user,
            }))]
        } else {
            vec![]
        }
    }

    /// Carries out what the person dialog asks for: saving the note or
    /// nickname written, unfriending or blocking, or a member's change with
    /// its reason.
    pub(super) fn answer_person(&mut self, text: String) -> Vec<Effect> {
        let Some(dialog) = self
            .state
            .person_dialog
            .as_mut()
            .filter(|dialog| !dialog.saving && dialog.text.is_some())
        else {
            return vec![];
        };
        let user = dialog.user.clone();
        let text = text.trim().to_owned();
        let command = match dialog.ask {
            PersonAsk::Call => {
                self.state.person_dialog = None;
                return self.call_person(user);
            }
            PersonAsk::Note => DiscordCommand::SetNote { user, note: text },
            PersonAsk::Nickname => DiscordCommand::SetNickname {
                user,
                nickname: text,
            },
            PersonAsk::Unfriend | PersonAsk::Block => {
                let change = if dialog.ask == PersonAsk::Block {
                    chat::RelationshipChange::Block
                } else {
                    chat::RelationshipChange::Unfriend
                };
                self.state.person_dialog = None;
                return self.change_relationship(user, change);
            }
            PersonAsk::ServerNickname | PersonAsk::Timeout | PersonAsk::Kick | PersonAsk::Ban => {
                let Some(server) = dialog.server.clone() else {
                    return vec![];
                };
                let change = members::change(dialog.ask, dialog.choice, text);
                DiscordCommand::Member {
                    server,
                    user,
                    change,
                }
            }
        };
        dialog.saving = true;
        dialog.error = None;
        vec![Effect::Backend(Command::Discord(command))]
    }

    /// Shows what a Discord snapshot says about the account and its lists.
    #[cfg(feature = "discord")]
    pub(super) fn show_snapshot(
        &mut self,
        snapshot: Arc<yapfast_discord::service::Snapshot>,
    ) -> Vec<Effect> {
        let was_online = self.state.discord_online;
        self.state.discord_online = snapshot.status == yapfast_discord::service::Status::Online;
        let mut extra_effects = Vec::new();
        if self.state.discord_online && !was_online {
            tracing::debug!(target: "yapfast_startup", "online account reached application state");
            if !self.state.preview
                && let Navigation::Server(server_id) = &self.state.navigation
                && let Some(guild) = discord::parse_server(server_id)
                && !self.state.shows_text()
            {
                extra_effects.push(Effect::Backend(Command::Discord(
                    DiscordCommand::ViewGuild {
                        guild: guild.to_owned(),
                    },
                )));
            }
        }
        // Without Matrix, the account is Discord's.
        #[cfg(not(feature = "matrix"))]
        {
            use yapfast_discord::service::Status;
            self.state.online = self.state.discord_online;
            self.state.account_status = Some(match &snapshot.status {
                Status::Online => "Online".into(),
                Status::Connecting => "Connecting to Discord...".into(),
                Status::Offline(reason) => reason.clone(),
            });
        }
        if self.state.discord_user != snapshot.user_id {
            self.invalidate_logger(true, Vec::new());
            self.set_translation_consent(false);
            self.clear_translations();
            self.state.discord_presence_preview = Default::default();
            if self.state.discord_user.is_some() {
                self.invalidate_report_on_account_change();
            }
            if self.state.discord_user.is_some()
                && self
                    .state
                    .search
                    .as_ref()
                    .is_some_and(|search| search.place.starts_with(discord::PREFIX))
            {
                extra_effects.extend(self.close_search());
            }
        }
        self.state.discord_linked = true;
        self.state.discord_user = snapshot.user_id.clone();
        if let Some(account) = &snapshot.account {
            self.update_account_details(account);
        }
        let restriction = snapshot
            .restriction
            .as_ref()
            .map(|r| chat::AccountRestriction {
                kind: match r.kind {
                    yapfast_discord::safety::RestrictionKind::UrgentSystemMessage => {
                        chat::RestrictionKind::UrgentSystemMessage
                    }
                    yapfast_discord::safety::RestrictionKind::Quarantined => {
                        chat::RestrictionKind::Quarantined
                    }
                    yapfast_discord::safety::RestrictionKind::LimitedAccess => {
                        chat::RestrictionKind::LimitedAccess
                    }
                    yapfast_discord::safety::RestrictionKind::VerificationRequired => {
                        chat::RestrictionKind::VerificationRequired
                    }
                    yapfast_discord::safety::RestrictionKind::Suspended => {
                        chat::RestrictionKind::Suspended
                    }
                },
                reason: r.reason.clone(),
                expires_at_ms: r.expires_at_ms,
            });
        if self.state.account_restriction != restriction {
            self.state.account_restriction = restriction;
            self.state.account_restriction_dismissed = false;
        }
        self.state.discord_presence =
            Some(snapshot.presence.clone()).filter(|presence| !presence.is_empty());
        self.state.discord_friends = snapshot.friends.clone();
        use yapfast_discord::service::Snapshot;
        // The tracker shares each list of people between snapshots while it
        // stays the same, so one the last snapshot shared shows already.
        let earlier = self.discord.as_deref();
        let changed = |same: fn(&Snapshot, &Snapshot) -> bool| {
            earlier.is_none_or(|earlier| !same(earlier, &snapshot))
        };
        if changed(|a, b| Arc::ptr_eq(&a.blocked_list, &b.blocked_list)) {
            self.state.discord_blocked = snapshot
                .blocked_list
                .iter()
                .map(|blocked| chat::Blocked {
                    id: blocked.user_id.clone(),
                    name: blocked.name.clone(),
                    username: blocked.username.clone(),
                    avatar: Some(blocked.avatar.clone()),
                })
                .collect();
        }
        self.state.discord_ignored = snapshot.ignored.clone();
        self.state.discord_names = Some(snapshot.names.clone());
        let mut voice_statuses = HashMap::new();
        let mut voice_start_times = HashMap::new();
        for server in &snapshot.servers {
            for channel in &server.voice_channels {
                let rid = crate::discord::room_id(&server.id, &channel.id);
                if let Some(status) = channel.voice_status.as_ref() {
                    voice_statuses.insert(rid.clone(), status.clone());
                }
                if let Some(&started_ms) = snapshot.voice_start_times.get(&channel.id)
                    && snapshot
                        .voice
                        .get(&channel.id)
                        .is_some_and(|m| !m.is_empty())
                {
                    voice_start_times.insert(rid, started_ms);
                }
            }
        }
        self.state.voice_statuses = voice_statuses;
        self.state.voice_start_times = voice_start_times;
        let mut call_message_ids = HashMap::new();
        for dm in &snapshot.conversations {
            if dm.call
                && let Some(message_id) = dm.call_message_id.as_ref()
            {
                call_message_ids.insert(
                    crate::discord::room_id(crate::discord::DM_GUILD, &dm.id),
                    message_id.clone(),
                );
            }
        }
        self.state.call_message_ids = call_message_ids;
        if changed(|a, b| Arc::ptr_eq(&a.friend_list, &b.friend_list)) {
            self.state.friends = snapshot
                .friend_list
                .iter()
                .map(|friend| chat::Friend {
                    id: friend.user_id.clone(),
                    name: friend.name.clone(),
                    nickname: friend.nickname.clone(),
                    avatar: Some(friend.avatar.clone()),
                    presence: friend.presence.map(discord::presence),
                    activity: friend.activity.clone(),
                    activities: friend.activities.clone(),
                })
                .collect();
        }
        self.state.custom_status =
            snapshot
                .custom_status
                .as_ref()
                .map(|custom| chat::CustomStatus {
                    text: custom.text.clone(),
                    emoji: custom.emoji_name.clone(),
                    emoji_id: custom.emoji_id.clone(),
                    expires_at_ms: custom.expires_at_ms,
                });
        self.state.discord_show_game = snapshot.show_game;
        self.state.soundboard_volume = snapshot
            .soundboard_volume
            .unwrap_or(yapfast_discord::soundboard::DEFAULT_VOLUME);
        if changed(|a, b| Arc::ptr_eq(&a.join_sounds, &b.join_sounds)) {
            self.state.join_sounds = snapshot
                .join_sounds
                .iter()
                .map(|join| JoinSound {
                    server: join.server.clone(),
                    sound: join.sound.clone(),
                    guild: join.guild.clone(),
                })
                .collect();
        }
        self.state.discord_presence_preview = if self.state.discord_online && snapshot.show_game {
            snapshot.presence_preview.clone()
        } else {
            yapfast_discord::gateway::PresencePreview {
                sent: None,
                pending: snapshot.show_game && snapshot.presence_preview.pending,
                ..Default::default()
            }
        };
        let playing = snapshot.playing.as_deref();
        let rpc_timing = playing
            .and_then(|p| p.rpc_timing)
            .filter(|_| self.state.discord_online && snapshot.show_game);
        // Snapshots come often; the game rarely changes.
        let shown = self.state.discord_playing.as_ref();
        if shown.map(|shown| {
            (
                shown.name.as_str(),
                shown.started_ms,
                &shown.activity,
                shown.rpc_timing,
            )
        }) != playing.map(|playing| {
            (
                playing.name.as_str(),
                playing.started_ms,
                &playing.activity,
                rpc_timing,
            )
        }) {
            tracing::debug!(target: "yapfast_media", source = "discord_snapshot",
                active = playing.is_some(), "activity snapshot received");
            self.state.discord_playing = playing.map(|playing| chat::Playing {
                rpc_timing,
                name: playing.name.clone(),
                started_ms: playing.started_ms,
                activity: playing.activity.clone(),
            });
        }
        if changed(|a, b| Arc::ptr_eq(&a.friend_requests, &b.friend_requests)) {
            self.state.friend_requests = snapshot
                .friend_requests
                .iter()
                .map(|request| chat::FriendRequest {
                    id: request.user_id.clone(),
                    name: request.name.clone(),
                    avatar: Some(request.avatar.clone()),
                    incoming: request.incoming,
                    spam: request.spam,
                })
                .collect();
        }
        // The earlier snapshot still holds its servers' categories and roles,
        // so sharing them means nothing about them changed.
        let changed = self.discord.as_ref().is_none_or(|earlier| {
            snapshot.servers.len() != earlier.servers.len()
                || snapshot
                    .servers
                    .iter()
                    .zip(&earlier.servers)
                    .any(|(now, then)| {
                        now.id != then.id
                            || !Arc::ptr_eq(&now.categories, &then.categories)
                            || !Arc::ptr_eq(&now.roles, &then.roles)
                    })
        });
        if changed {
            self.state.category_changes = self.state.category_changes.wrapping_add(1);
        }
        let emoji_changed = self.discord.as_ref().is_none_or(|earlier| {
            snapshot.servers.len() != earlier.servers.len()
                || snapshot
                    .servers
                    .iter()
                    .zip(&earlier.servers)
                    .any(|(now, then)| now.id != then.id || !Arc::ptr_eq(&now.emojis, &then.emojis))
        });
        let stickers_changed = self.discord.as_ref().is_none_or(|earlier| {
            snapshot.servers.len() != earlier.servers.len()
                || snapshot
                    .servers
                    .iter()
                    .zip(&earlier.servers)
                    .any(|(now, then)| {
                        now.id != then.id || !Arc::ptr_eq(&now.stickers, &then.stickers)
                    })
        });
        self.discord = Some(snapshot);
        let mut effects = self.list_discord();
        // Automatically clear silenced calls once the call ends, stops ringing us,
        // or is replaced by a back-to-back call with a new `message_id`.
        self.state.silenced_calls.retain(|room_id, silenced_msg| {
            let still_incoming = self
                .state
                .rooms
                .iter()
                .any(|room| room.id == *room_id && room.incoming);
            if !still_incoming {
                return false;
            }
            match (
                silenced_msg.as_deref(),
                self.state.call_message_ids.get(room_id).map(String::as_str),
            ) {
                (Some(silenced), Some(current)) => silenced == current,
                _ => true,
            }
        });
        effects.extend(extra_effects);
        self.refresh_browse();
        effects.extend(self.follow_server_settings());
        effects.extend(self.follow_channel_settings());
        effects.extend(self.mark_discord_read());
        effects.extend(self.mark_aside_read());
        // Posts that came to the forum on screen want their first messages.
        effects.extend(self.ask_starters());
        if emoji_changed {
            self.emoji_cache_current = false;
            effects.extend(self.prefetch_emoji());
        }
        effects.extend(self.prefetch_gifs());
        effects.extend(self.prefetch_server_icons());
        // The sticker picker's default packs, their pictures fetched ahead,
        // so it opens at once.
        effects.extend(self.load_sticker_packs());
        // Every server's stickers come with the snapshot, as Discord's client
        // reads them from READY: their pictures are fetched ahead as a list
        // comes or changes, and an open picker lists what changed.
        if stickers_changed {
            if self.state.stickers.open {
                self.follow_sticker_server();
            }
            effects.extend(self.prefetch_stickers());
        }
        effects.extend(self.ask_activity());
        effects
    }

    /// Fetches every server's icon into the disk cache ahead of the sticker
    /// and emoji pickers, whose rails show them all: each is a small picture,
    /// and asking for them as a picker opens leaves the rail blank meanwhile.
    #[cfg(feature = "discord")]
    fn prefetch_server_icons(&mut self) -> Option<Effect> {
        let icons: Vec<String> = self
            .discord
            .as_ref()?
            .servers
            .iter()
            .filter_map(|server| server.icon.clone())
            .collect();
        let icons: Vec<String> = icons
            .into_iter()
            .filter(|url| !url.is_empty() && self.server_icons_prefetched.insert(url.clone()))
            .filter(|url| !yapfast_discord::cache::picture_is_kept(url))
            .collect();
        (!icons.is_empty()).then_some(Effect::Backend(Command::Discord(
            DiscordCommand::PrefetchPictures(icons),
        )))
    }

    /// Warms the account's custom emoji cache even if avatars or some emoji
    /// were cached already. The URL set shared with the picker also catches
    /// emoji added by a later snapshot without queuing the old ones again.
    #[cfg(feature = "discord")]
    fn prefetch_emoji(&mut self) -> Vec<Effect> {
        self.cache_emoji_pictures()
    }

    /// Forgets the Discord account after it was unlinked.
    pub(super) fn forget_discord(&mut self) -> Vec<Effect> {
        #[cfg(feature = "discord")]
        {
            self.discord = None;
            self.discord_index = discord::Index::default();
            self.emoji_prefetched.clear();
            self.emoji_cache_current = false;
        }
        self.state.discord_linked = false;
        self.state.discord_online = false;
        self.state.discord_user = None;
        self.state.switching_account = false;
        self.state.manage_accounts_adding = false;
        self.state.manage_accounts_error = None;
        self.state.account_settings = Default::default();
        self.state.account_profile = None;
        self.state.account_restriction = None;
        self.state.account_restriction_dismissed = false;
        self.state.discord_friends = Arc::default();
        self.state.discord_blocked.clear();
        self.state.discord_ignored = Arc::default();
        self.forget_activity_feed();
        #[cfg(feature = "discord")]
        {
            self.state.discord_names = None;
        }
        self.state.person_dialog = None;
        self.invalidate_report_on_account_change();
        self.state.server_settings = None;
        self.state.channel_settings = None;
        self.state.browse = None;
        self.state.mfa.clear();
        self.state.friends.clear();
        self.state.friend_requests.clear();
        self.state.custom_status = None;
        self.state.discord_show_game = false;
        self.state.discord_playing = None;
        #[cfg(feature = "discord")]
        {
            self.state.discord_presence_preview = Default::default();
        }
        self.state.join_sounds.clear();
        self.state.sound_catalog = None;
        self.state.gifs = Default::default();
        self.state.favorite_gifs = None;
        self.state.stickers = Default::default();
        self.state.typing_colors.clear();
        self.state.invite_cards.clear();
        self.state.profile_tile_colors.clear();
        self.state.profile_effects.clear();
        self.state.voice_statuses.clear();
        self.state.voice_start_times.clear();
        self.state.call_message_ids.clear();
        self.state.silenced_calls.clear();
        self.state.places_used = Default::default();
        self.state.discord_emojis = Default::default();
        self.state.app_commands = Default::default();
        self.state.server_previews.clear();
        self.peek_cache.clear();
        self.state.peek = None;
        self.state.stream_preview = None;
        self.visible_messages.clear();
        self.aside_visible.clear();
        self.state.found_members.clear();
        self.state.mention_groups.clear();
        self.state.locked_roles.clear();
        self.set_translation_consent(false);
        self.clear_translations();
        self.invalidate_logger(true, Vec::new());
        self.state.picture_changes = self.state.picture_changes.wrapping_add(1);
        let mut effects = Vec::new();
        if self
            .state
            .search
            .as_ref()
            .is_some_and(|search| search.place.starts_with(discord::PREFIX))
        {
            effects.extend(self.close_search());
        }
        effects.extend(self.show_lists());
        effects
    }

    pub(super) fn open_manage_accounts(&mut self) -> Vec<Effect> {
        if self.state.preview || !cfg!(feature = "discord") {
            return vec![];
        }
        self.state.manage_accounts_open = true;
        self.state.manage_accounts_adding = false;
        self.state.manage_accounts_error = None;
        vec![]
    }

    pub(super) fn close_manage_accounts(&mut self) -> Vec<Effect> {
        self.state.manage_accounts_open = false;
        self.state.manage_accounts_adding = false;
        self.state.manage_accounts_error = None;
        if self.state.discord_link.take().is_some() {
            vec![Effect::StopDiscordLink]
        } else {
            vec![]
        }
    }

    pub(super) fn start_add_account(&mut self) -> Vec<Effect> {
        if self.state.preview || self.state.switching_account || !cfg!(feature = "discord") {
            return vec![];
        }
        self.state.manage_accounts_open = true;
        self.state.manage_accounts_adding = true;
        self.state.manage_accounts_error = None;
        if self.state.discord_link.take().is_some() {
            vec![Effect::StopDiscordLink]
        } else {
            vec![]
        }
    }

    pub(super) fn cancel_add_account(&mut self) -> Vec<Effect> {
        self.state.manage_accounts_adding = false;
        if self.state.discord_link.take().is_some() {
            vec![Effect::StopDiscordLink]
        } else {
            vec![]
        }
    }

    pub(super) fn switch_discord_account(&mut self, user_id: String) -> Vec<Effect> {
        if self.state.preview
            || self.state.switching_account
            || !cfg!(feature = "discord")
            || self.state.discord_user.as_deref() == Some(user_id.as_str())
        {
            self.state.manage_accounts_open = false;
            return vec![];
        }
        #[cfg(feature = "discord")]
        {
            self.state.switching_account = true;
            self.state.manage_accounts_error = None;
            let next_gen = self.next_discord_generation.0.wrapping_add(1).max(2);
            self.next_discord_generation.0 = next_gen;
            vec![Effect::Backend(Command::Discord(
                DiscordCommand::SwitchAccount {
                    user_id,
                    generation: next_gen,
                },
            ))]
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = user_id;
            vec![]
        }
    }

    pub(super) fn logout_discord_account(&mut self, user_id: String) -> Vec<Effect> {
        self.remove_discord_account(user_id, false)
    }

    pub(super) fn remove_discord_account(
        &mut self,
        user_id: String,
        server_closed: bool,
    ) -> Vec<Effect> {
        if self.state.preview || self.state.switching_account || !cfg!(feature = "discord") {
            return vec![];
        }
        #[cfg(feature = "discord")]
        {
            let was_active = self.state.discord_user.as_deref() == Some(user_id.as_str());
            let generation = if was_active {
                self.state.switching_account = true;
                let next_gen = self.next_discord_generation.0.wrapping_add(1).max(2);
                self.next_discord_generation.0 = next_gen;
                next_gen
            } else {
                self.discord_generation.0
            };
            self.state.manage_accounts_error = None;
            vec![Effect::Backend(Command::Discord(
                DiscordCommand::RemoveAccount {
                    user_id,
                    generation,
                    server_closed,
                },
            ))]
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = (user_id, server_closed);
            vec![]
        }
    }

    #[cfg(feature = "discord")]
    pub(super) fn discord_switched(
        &mut self,
        generation: u64,
        active: Option<String>,
        accounts: Vec<yapfast_discord::token::SavedAccount>,
    ) -> Vec<Effect> {
        self.invalidate_logger(true, Vec::new());
        self.set_translation_consent(false);
        self.clear_translations();
        self.discord_generation.0 = generation;
        self.next_discord_generation.0 = self.next_discord_generation.0.max(generation);
        self.state.switching_account = false;
        self.state.manage_accounts_open = false;
        self.state.manage_accounts_adding = false;
        self.state.manage_accounts_error = None;
        self.state.discord_link = None;
        self.state.discord_accounts = accounts.clone();
        self.state.discord_user = active.clone();
        self.state.discord_linked = active.is_some();

        // Clear all per-account UI, composer, and timeline state before returning to Home.
        self.state.selected = None;
        self.state.aside = None;
        self.state.messages = Arc::default();
        self.state.members = None;
        self.state.members_version = self.state.members_version.wrapping_add(1);
        self.state.typing.clear();
        self.state.topic = None;
        self.state.drafts.clear();
        self.state.compose.clear();
        self.state.staged.clear();
        self.state.sending = None;
        self.state.composer_error = None;
        self.state.account_restriction = None;
        self.state.account_restriction_dismissed = false;
        self.state.account_profile = None;
        self.state.account_settings = Default::default();
        self.state.status_editor = None;
        self.state.new_dm = None;
        self.state.pins = None;
        self.state.add_people = None;
        self.state.viewer = None;
        self.state.video = None;
        self.state.profile = None;
        self.state.panel_profile = None;
        self.state.role = None;
        self.state.forwarding = None;
        self.state.confirm_delete = None;
        self.state.confirm_end_poll = None;
        self.state.poll_draft = None;
        self.state.edit_history = None;
        if self
            .state
            .voice
            .room
            .as_deref()
            .is_some_and(|room| Network::of(room) == Network::Discord)
        {
            self.state.voice.phase = voice::Phase::Disconnected;
            self.state.voice.room = None;
            self.state.voice.name.clear();
            self.state.voice.participants.clear();
            self.state.voice.sharing = None;
            self.state.voice.watching.clear();
            self.state.voice.reconnecting_watches.clear();
            self.state.voice.link = None;
            self.state.voice.soundboard = None;
        }
        self.state.threads = None;
        self.state.forum = None;
        self.state.new_thread = None;
        self.state.new_post = None;
        self.state.hovered_reaction = None;
        self.state.reaction_tips.clear();
        self.state.reactions = None;
        self.state.nav_back.clear();
        self.state.nav_forward.clear();
        self.state.nav_walking = false;
        self.state.first_unread = None;
        self.state.seen = None;
        self.state.pictures.clear();
        self.requested_pictures.clear();
        self.let_go_emoji.clear();
        self.effect_pictures.clear();
        self.server_icons_prefetched.clear();
        self.searched.clear();
        self.shown.clear();
        self.last_selected.clear();
        self.last_member_range = None;
        self.pictured_timeline = Arc::default();
        self.pictured_aside = Arc::default();
        self.with_blocked = None;
        self.pictures_kept = 0;
        self.non_emoji_picture_bytes = 0;
        self.pictures_kept_bytes = 0;
        self.large_banner_arrivals = 0;
        self.emoji_pictures = 0;
        self.pending_open = None;
        self.pending_aside = None;
        self.first_message = None;
        self.starting_dm = false;
        self.pending_call = false;
        self.pending_message = None;
        self.sent_draft = None;
        self.quick_sent_gif = None;
        self.server_preview_order.clear();
        self.sent_files.clear();
        self.search_request = self.search_request.wrapping_add(1);
        self.next_report_request = self.next_report_request.wrapping_add(1);

        self.state.navigation = Navigation::DirectMessages;
        self.state.dm_screen = Some(DmScreen::Friends);
        self.state.selection_version = self.state.selection_version.wrapping_add(1);

        #[cfg(not(feature = "matrix"))]
        if let Some(id) = &active
            && let Some(acc) = accounts.iter().find(|a| &a.id == id)
        {
            self.state.account_name = Some(acc.name.clone());
            self.state.account_username = Some(acc.username.clone());
            self.state.account_avatar = acc.avatar.clone();
            self.state.account_decoration = None;
            self.state.account_nameplate = None;
            self.state.account_status = Some("Connecting to Discord...".into());
        } else if active.is_none() {
            self.state.account_name = None;
            self.state.account_username = None;
            self.state.account_avatar = None;
            self.state.account_decoration = None;
            self.state.account_nameplate = None;
            self.state.account_status = None;
        }

        let effects = self.forget_discord();
        // forget_discord clears discord_linked/discord_user; restore switched target metadata.
        self.state.discord_linked = active.is_some();
        self.state.discord_user = active;
        effects
    }
}

#[cfg(all(test, feature = "discord"))]
mod tests {
    use super::*;

    #[test]
    fn discord_switched_clears_all_per_account_caches_and_profile_when_none() {
        let mut app = Application::default();
        app.state.gifs.open = true;
        app.state.favorite_gifs = Some(vec![]);
        app.state.stickers.open = true;
        app.state
            .typing_colors
            .insert("r1".into(), HashMap::from([("alice".into(), 0xff0000)]));
        app.state
            .voice_statuses
            .insert("v1".into(), "chilling".into());
        app.state
            .voice_start_times
            .insert("v1".into(), 1_700_000_000_000);
        app.state.call_message_ids.insert("dm1".into(), "m1".into());
        app.state
            .silenced_calls
            .insert("dm1".into(), Some("m1".into()));
        app.state.profile_tile_colors.insert("u1".into(), 0x123456);
        app.state.locked_roles.push("role1".into());
        app.visible_messages.push("m1".into());
        app.aside_visible.push("m2".into());
        app.peek_cache.push_back(("r1".into(), 1, vec![]));
        app.state.account_name = Some("Alice".into());
        app.state.account_username = Some("alice".into());
        app.state.account_avatar = Some("https://cdn/a.png".into());
        app.state.account_status = Some("Online".into());
        app.state.translations.insert(
            "d:1".into(),
            crate::translate::MessageTranslation {
                room: "discord:1:2".into(),
                status: crate::translate::TranslationStatus::Ready {
                    text: "Привет".into(),
                    source_lang: Some("en".into()),
                    target_lang: "ru".into(),
                },
                visible: true,
                source_text: "Hello".into(),
            },
        );
        app.translate_order.push_back("d:1".into());
        app.translate_in_flight.insert(
            7,
            crate::application::translate::PendingTranslation {
                room: "discord:1:2".into(),
                item: "d:2".into(),
                target_lang: "ru".into(),
                source_text: "Secret".into(),
                auto: true,
                account: Some("100".into()),
                session: 1,
                cancel: tokio::sync::watch::channel(()).0,
            },
        );
        app.translate_cache.insert(
            "ru".into(),
            "Hello".into(),
            "Привет".into(),
            Some("en".into()),
        );
        app.auto_translated_items.insert("d:1".into());
        let translations_version_before = app.state.translations_version;
        let changes_before = app.state.picture_changes;

        app.discord_switched(2, None, vec![]);

        assert!(!app.state.gifs.open);
        assert!(app.state.favorite_gifs.is_none());
        assert!(!app.state.stickers.open);
        assert!(app.state.typing_colors.is_empty());
        assert!(app.state.voice_statuses.is_empty());
        assert!(app.state.voice_start_times.is_empty());
        assert!(app.state.call_message_ids.is_empty());
        assert!(app.state.silenced_calls.is_empty());
        assert!(app.state.profile_tile_colors.is_empty());
        assert!(app.state.locked_roles.is_empty());
        assert!(app.state.translations.is_empty());
        assert!(app.translate_order.is_empty());
        assert!(app.translate_in_flight.is_empty());
        assert!(app.translate_cache.is_empty());
        assert!(app.auto_translated_items.is_empty());
        assert_ne!(app.state.translations_version, translations_version_before);
        assert!(app.visible_messages.is_empty());
        assert!(app.aside_visible.is_empty());
        assert!(app.peek_cache.is_empty());
        assert_ne!(app.state.picture_changes, changes_before);
        #[cfg(not(feature = "matrix"))]
        {
            assert!(app.state.account_name.is_none());
            assert!(app.state.account_username.is_none());
            assert!(app.state.account_avatar.is_none());
            assert!(app.state.account_status.is_none());
        }
    }

    #[test]
    fn relinking_active_account_via_add_account_dispatches_switch_account() {
        let mut app = Application::default();
        app.state.discord_linked = true;
        app.state.discord_user = Some("100".into());
        app.state.manage_accounts_open = true;
        app.state.manage_accounts_adding = true;
        app.state.discord_link = Some(DiscordLink::Starting);
        let saved = yapfast_discord::token::SavedAccount {
            id: "100".into(),
            name: "Alice".into(),
            username: "alice".into(),
            avatar: None,
        };
        let effects = app.linking(crate::discord_link::Progress::Linked(saved));
        assert!(!app.state.manage_accounts_open);
        assert!(app.state.switching_account);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Backend(Command::Discord(DiscordCommand::SwitchAccount { user_id, .. }))
                if user_id == "100"
        )));
    }

    #[test]
    fn forget_discord_clears_account_settings_and_switching_account() {
        let mut app = Application::default();
        app.state.discord_linked = true;
        app.state.discord_online = true;
        app.state.discord_user = Some("100".into());
        app.state.account_settings.name = "Alice".into();
        let _ = app.account_settings_action(account_settings::AccountSettingsAction::Visible(true));
        assert!(app.state.account_settings.busy());
        app.state.switching_account = true;
        app.state.manage_accounts_adding = true;
        app.state.manage_accounts_error = Some("err".into());

        app.forget_discord();

        assert!(!app.state.switching_account);
        assert!(!app.state.manage_accounts_adding);
        assert!(app.state.manage_accounts_error.is_none());
        assert!(!app.state.account_settings.busy());
        assert!(app.state.account_settings.name.is_empty());
    }

    #[test]
    fn ask_person_allows_editing_own_note_only() {
        let mut app = Application::default();
        app.state.discord_user = Some("100".into());
        app.state.account_name = Some("Alice".into());

        // Block/Unfriend on self remains rejected.
        assert!(app.ask_person("100".into(), PersonAsk::Block).is_empty());
        assert!(app.state.person_dialog.is_none());

        // Note on self opens dialog and fetches note.
        let effects = app.ask_person("100".into(), PersonAsk::Note);
        assert!(matches!(
            app.state.person_dialog.as_ref(),
            Some(dialog) if dialog.user == "100" && dialog.name == "Alice" && dialog.ask == PersonAsk::Note
        ));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Backend(Command::Discord(DiscordCommand::Note { user })) if user == "100"
        )));
    }

    #[test]
    fn silence_call_sends_no_decline_survives_updates_and_resets_on_new_call() {
        use yapfast_discord::service::{Conversation, Snapshot, Status, VoiceMember};
        let mut app = Application::default();
        app.state.discord_linked = true;
        app.state.discord_online = true;
        let room_id = crate::discord::room_id(crate::discord::DM_GUILD, "grp1");
        let make_snap = |msg_id: Option<&str>, ringing_me: bool, extra_ringing: bool| {
            let member = |user_id: &str, name: &str, avatar: &str| VoiceMember {
                user_id: user_id.into(),
                name: name.into(),
                avatar: avatar.into(),
                color: None,
                muted: false,
                deafened: false,
                server_muted: false,
                server_deafened: false,
                streaming: false,
                video: false,
                elsewhere: false,
            };
            let mut ringing = Vec::new();
            if ringing_me {
                ringing.push(member("me", "Me", "https://cdn.example/me.png"));
            }
            if extra_ringing {
                ringing.push(member("u3", "Carol", "https://cdn.example/carol.png"));
            }
            let mut voice = HashMap::new();
            voice.insert(
                "grp1".into(),
                vec![member("u2", "Bob", "https://cdn.example/bob.png")],
            );
            Arc::new(Snapshot {
                status: Status::Online,
                user_id: Some("me".into()),
                conversations: vec![Arc::new(Conversation {
                    id: "grp1".into(),
                    name: "Squad".into(),
                    avatar: Some("https://cdn.example/group.png".into()),
                    group: true,
                    people: 3,
                    call: true,
                    call_message_id: msg_id.map(str::to_owned),
                    ringing,
                    ..Default::default()
                })],
                voice,
                ..Default::default()
            })
        };

        // Start viewing an unrelated server; incoming group call arrives -> requests all avatars!
        app.state.navigation = Navigation::Server(crate::discord::server_id("999"));
        let effects = app.apply(Event::Discord(make_snap(Some("call-1"), true, true)));
        let requested: Vec<String> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Backend(Command::Discord(DiscordCommand::Pictures(urls))) => Some(urls),
                _ => None,
            })
            .flatten()
            .cloned()
            .collect();
        assert!(
            requested
                .iter()
                .any(|u| u == "https://cdn.example/group.png")
        );
        assert!(requested.iter().any(|u| u == "https://cdn.example/bob.png"));
        assert!(
            requested
                .iter()
                .any(|u| u == "https://cdn.example/carol.png")
        );
        assert!(!app.state.is_call_silenced(&room_id));

        // Silence call -> sends ZERO backend commands (no DeclineCall / stop-ringing)!
        let silence_effects = app.dispatch(Action::SilenceCall(room_id.clone()));
        assert!(
            silence_effects.is_empty(),
            "silence must send zero decline commands"
        );
        assert!(app.state.is_call_silenced(&room_id));

        // Subsequent CALL_UPDATE (Carol declined, same call-1) keeps call silenced.
        let _ = app.apply(Event::Discord(make_snap(Some("call-1"), true, false)));
        assert!(app.state.is_call_silenced(&room_id));

        // Back-to-back new call (call-2) automatically clears silenced state so it rings again!
        let _ = app.apply(Event::Discord(make_snap(Some("call-2"), true, true)));
        assert!(!app.state.is_call_silenced(&room_id));

        // Re-silence, then call stops ringing us (CALL_DELETE / ringing_me = false) -> clears.
        assert!(
            app.dispatch(Action::SilenceCall(room_id.clone()))
                .is_empty()
        );
        assert!(app.state.is_call_silenced(&room_id));
        let _ = app.apply(Event::Discord(make_snap(Some("call-2"), false, false)));
        assert!(!app.state.is_call_silenced(&room_id));
    }

    #[test]
    fn viewing_server_with_voice_channel_emits_view_guild_for_channel_info() {
        use yapfast_discord::{
            marked::{MarkedServer, ServerMarks},
            ready,
            service::{Snapshot, Status},
        };

        let mut app = Application::default();
        let server = ready::server(&serde_json::json!({
            "id": "555",
            "owner_id": "99",
            "properties": {"name": "Voice Guild"},
            "roles": [{"id": "555", "name": "@everyone", "position": 0, "permissions": "1049600"}],
            "channels": [
                {"id": "556", "type": 2, "name": "Lounge", "position": 0}
            ]
        }))
        .unwrap();
        let snap = Arc::new(Snapshot {
            status: Status::Online,
            user_id: Some("1".into()),
            servers: vec![MarkedServer {
                server: Arc::new(server),
                marks: Arc::new(ServerMarks::default()),
            }],
            ..Default::default()
        });
        let _ = app.apply(Event::Discord(snap));
        let effects = app.dispatch(Action::Navigate(Navigation::Server(
            crate::discord::server_id("555"),
        )));
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::Backend(Command::Discord(DiscordCommand::ViewGuild { guild }))
                    if guild == "555"
            )),
            "navigating to a server with a voice channel selected must emit ViewGuild so Op 43 REQUEST_CHANNEL_INFO runs"
        );
    }
}
