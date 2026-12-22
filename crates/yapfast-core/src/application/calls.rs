//! Joining and switching calls, and answering them, and the sounds they make.

use super::*;
use crate::sounds::Sound;

/// The sound a change in the call makes: this account joining or leaving it,
/// or, while it's there, someone else connecting or going, or starting or
/// stopping a stream. People arriving together make one sound. Reconnecting makes none,
/// and nor do those a DM call is still ringing, until they answer.
pub(super) fn call_sounds(before: &voice::State, after: &voice::State) -> Vec<Effect> {
    let here = |state: &voice::State| matches!(state.phase, Phase::Connected | Phase::Reconnecting);
    if after.phase == Phase::Connected && (!here(before) || before.room != after.room) {
        return vec![Effect::Sound(Sound::Join)];
    }
    if here(before) && !here(after) {
        return vec![Effect::Sound(Sound::Leave)];
    }
    let sharing_started = |state: &voice::State| {
        state.sharing.as_ref().is_some_and(|share| {
            matches!(
                share.phase,
                voice::SharePhase::Live | voice::SharePhase::Reconnecting
            )
        })
    };
    if here(before) && here(after) && before.room == after.room {
        match (sharing_started(before), sharing_started(after)) {
            (false, true) => return vec![Effect::OwnStreamSound(Sound::StreamStart)],
            (true, false) => return vec![Effect::OwnStreamSound(Sound::StreamStop)],
            _ => {}
        }
    }
    let others = |state: &voice::State| -> HashSet<String> {
        state
            .participants
            .iter()
            .filter(|person| !person.local && person.connected)
            .map(|person| person.id.clone())
            .collect()
    };
    let sound = if before.phase == Phase::Connected && after.phase == Phase::Connected {
        let (before, after) = (others(before), others(after));
        if !after.is_subset(&before) {
            Some(Sound::Join)
        } else if !before.is_subset(&after) {
            Some(Sound::Leave)
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| stream_sound(before, after))
    .or_else(|| viewer_sound(before, after));
    sound.map(Effect::Sound).into_iter().collect()
}

/// Someone else already in the call going live, or ending their stream.
/// Those streaming as this account arrives, or as they arrive, make only the
/// sound of joining, and those leaving mid-stream the sound of leaving, which
/// come first.
fn stream_sound(before: &voice::State, after: &voice::State) -> Option<Sound> {
    if before.phase != Phase::Connected
        || after.phase != Phase::Connected
        || before.room != after.room
    {
        return None;
    }
    fn streaming(state: &voice::State) -> HashSet<&str> {
        state
            .participants
            .iter()
            .filter(|person| !person.local && person.connected && person.streaming)
            .map(|person| person.id.as_str())
            .collect()
    }
    let (before, after) = (streaming(before), streaming(after));
    if !after.is_subset(&before) {
        Some(Sound::StreamStart)
    } else if !before.is_subset(&after) {
        Some(Sound::StreamStop)
    } else {
        None
    }
}

/// Someone else starting or stopping watching this account's stream, or the
/// one it watches, while that stream goes on.
fn viewer_sound(before: &voice::State, after: &voice::State) -> Option<Sound> {
    let me = after
        .participants
        .iter()
        .find(|person| person.local)
        .map(|person| person.id.as_str());
    // Each viewer by the stream they watch: this account's, as none, or the
    // streamer's id.
    let viewers = |state: &voice::State| -> HashSet<(Option<String>, String)> {
        let mine = state
            .sharing
            .iter()
            .flat_map(|sharing| sharing.viewers.iter().map(|viewer| (None, viewer)));
        let watched = state.watching.iter().flat_map(|watching| {
            watching
                .viewers
                .iter()
                .map(|viewer| (Some(watching.user.clone()), viewer))
        });
        mine.chain(watched)
            .filter(|(_, viewer)| Some(viewer.as_str()) != me)
            .map(|(stream, viewer)| (stream, viewer.clone()))
            .collect()
    };
    let streams = |state: &voice::State| -> HashSet<Option<String>> {
        let mine = state.sharing.as_ref().map(|_| None);
        let watched = state
            .watching
            .iter()
            .map(|watching| Some(watching.user.clone()));
        mine.into_iter().chain(watched).collect()
    };
    let lasting = streams(before);
    let lasting: HashSet<_> = lasting.intersection(&streams(after)).cloned().collect();
    let (before, after) = (viewers(before), viewers(after));
    let changed = |from: &HashSet<(Option<String>, String)>, to: &HashSet<_>| {
        from.difference(to)
            .any(|(stream, _)| lasting.contains(stream))
    };
    if changed(&after, &before) {
        Some(Sound::ViewerJoin)
    } else if changed(&before, &after) {
        Some(Sound::ViewerLeave)
    } else {
        None
    }
}

impl AppState {
    /// Keep choices while navigating, including a ringing -> connected transition.
    /// Only enter a scope when the stage actually appears in the selected room.
    pub fn call_member_list(&mut self) -> Option<bool> {
        let active = self.voice.room.as_deref().filter(|_| self.voice.active());
        self.call_members.retain(|id, _| {
            active == Some(id)
                || self
                    .rooms
                    .iter()
                    .any(|r| r.id == *id && (r.incoming || !r.people.is_empty()))
        });
        if !self.lists_members() {
            return None;
        }
        let room = self
            .selected_room()
            .filter(|r| r.direct && r.capabilities.dm_calls)?;
        if active != Some(room.id.as_str()) && !room.incoming && room.people.is_empty() {
            return None;
        }
        if let Some(&shown) = self.call_members.get(&room.id)
            && (shown.is_some() || active != Some(room.id.as_str()))
        {
            return shown;
        }
        self.call_members.insert(room.id.clone(), Some(false));
        Some(false)
    }

    pub fn set_call_member_list(&mut self, shown: bool) -> bool {
        if let Some(Some(choice)) = self
            .selected
            .as_ref()
            .and_then(|id| self.call_members.get_mut(id))
        {
            *choice = shown;
            return true;
        }
        false
    }

    pub fn is_ringing_participant(&self, person: &voice::Participant) -> bool {
        !person.local
            && !person.connected
            && self.voice.active()
            && self
                .voice
                .room
                .as_deref()
                .and_then(|id| self.rooms.iter().find(|r| r.id == id))
                .is_some_and(|room| {
                    room.direct
                        && room
                            .ringing
                            .iter()
                            .any(|p| !p.elsewhere && p.id == person.id)
                        && !room.people.iter().any(|p| p.id == person.id)
                })
    }

    pub fn solo_dm_call(&self) -> bool {
        if self.voice.phase != Phase::Connected {
            return false;
        }
        let Some(room_id) = self.voice.room.as_deref() else {
            return false;
        };
        let Some(room) = self.rooms.iter().find(|room| room.id == room_id) else {
            return false;
        };
        if !room.direct {
            return false;
        }
        let has_remote_voice = self
            .voice
            .participants
            .iter()
            .any(|person| !person.local && person.connected);
        let me_discord = self.discord_user.as_deref();
        let me_matrix = self.account.as_deref();
        let has_remote_room = room.people.iter().any(|person| {
            Some(person.id.as_str()) != me_discord && Some(person.id.as_str()) != me_matrix
        });
        !has_remote_voice && !has_remote_room && room.ringing.is_empty()
    }
}

pub(super) struct CallIntent {
    generation: u64,
    account: Option<String>,
    from: Option<String>,
    started: std::time::Instant,
    listed: bool,
    observed: bool,
}

impl Application {
    fn reset_call_intent(&mut self) {
        self.call_intent = None;
        self.state.pending_watch = None;
        self.state.pending_camera = None;
        self.state.switch_voice = None;
    }

    fn arm_call_intent(&mut self, listed: bool) {
        self.call_intent = Some(CallIntent {
            generation: self.discord_generation(),
            account: self.state.discord_user.clone(),
            from: self.state.voice.room.clone(),
            started: std::time::Instant::now(),
            listed,
            observed: false,
        });
    }

    fn pending_destination(&self) -> Option<&String> {
        self.state
            .pending_camera
            .as_ref()
            .or_else(|| self.state.pending_watch.as_ref().map(|p| &p.0))
    }

    pub(super) fn check_call_intent(&mut self) {
        let Some(intent) = &self.call_intent else {
            return;
        };
        let Some(room) = self.pending_destination() else {
            self.call_intent = None;
            return;
        };
        let expired = intent.generation != self.discord_generation()
            || intent.account != self.state.discord_user
            || intent.started.elapsed() >= std::time::Duration::from_secs(30);
        let lost = !self.state.rooms.iter().any(|r| {
            &r.id == room
                && !r.locked
                && !r.join_locked
                && !r.request
                && (!intent.listed
                    || self.state.pending_watch.as_ref().is_none_or(|(_, user)| {
                        r.people.iter().any(|p| &p.id == user && p.streaming)
                    }))
        });
        if expired || lost {
            self.reset_call_intent();
        }
    }

    pub(super) fn check_call_snapshot(&mut self, next: &voice::State) {
        self.check_call_intent();
        let Some(room) = self.pending_destination() else {
            return;
        };
        let destination = next.room.as_ref() == Some(room);
        let Some(intent) = &mut self.call_intent else {
            return;
        };
        if !destination {
            // A service Leave for A can arrive between confirming B and joining B.
            if next.room.is_some() && next.room != intent.from
                || !next.active() && next.error.is_some()
            {
                self.reset_call_intent();
            }
            return;
        }
        if next.phase == Phase::Leaving || next.phase == Phase::Disconnected {
            self.reset_call_intent();
            return;
        }
        if let Some((_, user)) = &self.state.pending_watch {
            let person = next.participants.iter().find(|p| p.id == *user);
            if person.is_some_and(|p| p.streaming && !p.local) {
                intent.observed = true;
            } else if person.is_some()
                || intent.observed
                    && next.phase == Phase::Connected
                    && !next.participants.is_empty()
            {
                self.reset_call_intent();
            }
        }
    }

    pub(super) fn request_join_voice(&mut self, id: String) -> Vec<Effect> {
        self.reset_call_intent();
        self.join_destination(id)
    }

    fn join_destination(&mut self, id: String) -> Vec<Effect> {
        if !self.state.can_join_voice(&id) {
            return vec![];
        }
        if self.state.voice.active() {
            if self.state.voice.room.as_ref() != Some(&id) {
                self.state.switch_voice = Some(id);
            }
            vec![]
        } else {
            self.voice_command(voice::Command::Join(id))
        }
    }

    /// Joins a room's call and, once it is connected, turns the camera on,
    /// as Discord's video call button does; in a call already, only the
    /// camera goes on.
    pub(super) fn request_video_call(&mut self, id: String) -> Vec<Effect> {
        self.reset_call_intent();
        if !self.state.can_join_voice(&id) {
            return vec![];
        }
        if self.state.voice.active() && self.state.voice.room.as_ref() == Some(&id) {
            if self.state.voice.phase == Phase::Connected
                && self.state.voice.can_film
                && self.state.voice.camera_phase == voice::CameraPhase::Off
            {
                return self.voice_command(voice::Command::Video(true));
            }
            return vec![];
        }
        self.state.pending_camera = Some(id.clone());
        self.arm_call_intent(false);
        self.join_destination(id)
    }

    /// Turns the camera on for the call [`AppState::pending_camera`] waits
    /// for, once it connects.
    pub(super) fn film_when_connected(&mut self) -> Vec<Effect> {
        let voice = &self.state.voice;
        let ready = self.state.pending_camera.as_ref().is_some_and(|room| {
            voice.phase == Phase::Connected && voice.room.as_ref() == Some(room)
        });
        if ready && self.state.switch_voice.is_none() {
            let Some(room) = self.state.pending_camera.take() else {
                return vec![];
            };
            if !self.state.can_join_voice(&room)
                || (room.starts_with("discord:") && !voice.can_film)
            {
                return vec![];
            }
            return self.voice_command(voice::Command::Video(true));
        }
        vec![]
    }

    pub(super) fn accept_call(&mut self, id: String) -> Vec<Effect> {
        if !self.state.can_join_voice(&id) {
            return vec![];
        }
        self.state.silenced_calls.remove(&id);
        self.reset_call_intent();
        // What's on screen stays, as in Discord's client: the call shows in
        // the voice dock, and the DM opens from there or from its row.
        let mut effects = vec![];
        if self.state.voice.room.as_ref() != Some(&id) || !self.state.voice.active() {
            if self.state.voice.active() {
                effects.extend(self.voice_command(voice::Command::Leave));
            }
            effects.extend(self.voice_command(voice::Command::Join(id)));
        }
        effects
    }

    pub(super) fn confirm_voice_switch(&mut self) -> Vec<Effect> {
        self.check_call_intent();
        let Some(id) = self.state.switch_voice.take() else {
            return vec![];
        };
        if !self.state.can_join_voice(&id) {
            self.state.pending_watch = None;
            self.state.pending_camera = None;
            return vec![];
        }
        // Preserve intentional pending watch / camera targeting this confirmed destination
        // across Leave (which otherwise clears both fields).
        let watch = self
            .state
            .pending_watch
            .take()
            .filter(|(room, _)| room == &id);
        let camera = self.state.pending_camera.take().filter(|room| room == &id);
        let intent = self.call_intent.take();
        let mut effects = if self.state.voice.active() {
            self.voice_command(voice::Command::Leave)
        } else {
            vec![]
        };
        self.call_intent = intent;
        self.state.pending_watch = watch;
        self.state.pending_camera = camera;
        effects.extend(self.voice_command(voice::Command::Join(id)));
        effects.extend(self.watch_when_connected());
        effects.extend(self.film_when_connected());
        effects
    }

    /// Joins `room`'s call (respecting voice-switch confirmation when already in another call)
    /// and starts watching `user`'s stream once connected and streaming.
    pub(super) fn request_watch_call_stream(&mut self, room: String, user: String) -> Vec<Effect> {
        self.reset_call_intent();
        if !self.state.can_join_voice(&room) {
            return vec![];
        }
        let voice = &self.state.voice;
        let here = voice.active() && voice.room.as_ref() == Some(&room);
        let call = voice
            .participants
            .iter()
            .find(|person| here && person.id == user);
        let listed = self
            .state
            .rooms
            .iter()
            .find(|listed| listed.id == room)
            .and_then(|listed| listed.people.iter().find(|person| person.id == user));
        let me = call.is_some_and(|person| person.local)
            || self.state.discord_user.as_deref() == Some(user.as_str())
            || self.state.account.as_deref() == Some(user.as_str());
        let streaming = call.is_some_and(|person| person.streaming)
            || listed.is_some_and(|person| person.streaming);
        if me || !streaming {
            return vec![];
        }
        self.arm_call_intent(listed.is_some_and(|p| p.streaming));
        if here {
            self.state.pending_watch = Some((room, user));
            return self.watch_when_connected();
        }
        self.state.pending_camera = None;
        self.state.pending_watch = Some((room.clone(), user));
        if self.state.voice.active() {
            self.state.switch_voice = Some(room);
            vec![]
        } else {
            self.voice_command(voice::Command::Join(room))
        }
    }

    /// Someone in a voice channel's list was clicked: shows the channel,
    /// and watches them if they share their screen. Watching from outside
    /// the call joins it once asked, as [`AppState::switch_voice`] does, and
    /// [`Self::watch_when_connected`] then watches.
    pub(super) fn show_voice_person(&mut self, room: String, user: String) -> Vec<Effect> {
        let voice = &self.state.voice;
        let here = voice.active() && voice.room.as_ref() == Some(&room);
        let call = voice
            .participants
            .iter()
            .find(|person| here && person.id == user);
        let listed = self
            .state
            .rooms
            .iter()
            .find(|listed| listed.id == room)
            .and_then(|listed| listed.people.iter().find(|person| person.id == user));
        let me = call.is_some_and(|person| person.local)
            || self.state.discord_user.as_ref() == Some(&user);
        let streaming = call.is_some_and(|person| person.streaming)
            || listed.is_some_and(|person| person.streaming);
        // When clicking a non-streaming participant already on the call stage,
        // open their profile directly rather than reloading the room and trimming pictures.
        if here
            && !streaming
            && !self.state.voice_chat
            && self.state.selected.as_ref() == Some(&room)
        {
            return self.show_profile(user, false);
        }
        let listed_live = listed.is_some_and(|p| p.streaming);
        let mut effects = self.dispatch(Action::Open(room.clone()));
        if me || !streaming || self.state.selected.as_ref() != Some(&room) {
            return effects;
        }
        self.reset_call_intent();
        self.arm_call_intent(listed_live);
        if here {
            self.state.pending_watch = Some((room, user));
            effects.extend(self.watch_when_connected());
        } else if self.state.can_join_voice(&room) {
            self.state.switch_voice = Some(room.clone());
            self.state.pending_watch = Some((room, user));
        }
        effects
    }

    /// Watches the stream [`AppState::pending_watch`] waits for, once its
    /// call is connected and they show sharing in it.
    pub(super) fn watch_when_connected(&mut self) -> Vec<Effect> {
        let voice = &self.state.voice;
        let ready = self
            .state
            .pending_watch
            .as_ref()
            .is_some_and(|(room, user)| {
                voice.phase == Phase::Connected
                    && voice.room.as_ref() == Some(room)
                    && voice
                        .participants
                        .iter()
                        .any(|person| &person.id == user && person.streaming)
            });
        if self.state.switch_voice.is_some() {
            return vec![];
        }
        match self.state.pending_watch.take_if(|_| ready) {
            Some((room, user))
                if self.state.can_join_voice(&room)
                    && voice.participants.iter().any(|p| p.id == user && !p.local) =>
            {
                self.voice_command(voice::Command::Watch(user))
            }
            _ => vec![],
        }
    }

    /// A call command, with the sound of muting or deafening in a call.
    pub(super) fn voice_command(&mut self, command: voice::Command) -> Vec<Effect> {
        let connected = self.state.voice.phase == Phase::Connected;
        let sound = match &command {
            _ if !connected => None,
            voice::Command::Deafen(true) => Some(Sound::Deafen),
            // Unmuting undeafens too.
            voice::Command::Deafen(false) | voice::Command::Mute(false)
                if self.state.voice.deafened =>
            {
                Some(Sound::Undeafen)
            }
            voice::Command::Mute(true) => Some(Sound::Mute),
            voice::Command::Mute(false) => Some(Sound::Unmute),
            _ => None,
        };
        let mut effects = self.voice_command_quietly(command);
        effects.extend(sound.map(Effect::Sound));
        effects
    }

    pub(super) fn set_fake_deafen_plugin(&mut self, enabled: bool) -> Vec<Effect> {
        self.fake_deafen_plugin_disabled = !enabled;
        if enabled {
            return vec![];
        }
        let needs_clear = self.state.voice.active()
            || self.state.voice.fake_deafen
            || self.fake_deafen_desired == Some(true);
        self.fake_deafen_desired = Some(false);
        if needs_clear {
            self.voice_command_quietly(voice::Command::FakeDeafen(false))
        } else {
            vec![]
        }
    }

    pub(super) fn toggle_fake_deafen(&mut self) -> Vec<Effect> {
        if self.fake_deafen_plugin_disabled || !self.state.voice.active() {
            return vec![];
        }
        let current = self
            .fake_deafen_desired
            .unwrap_or(self.state.voice.fake_deafen);
        let next = !current;
        self.fake_deafen_desired = Some(next);
        self.voice_command_quietly(voice::Command::FakeDeafen(next))
    }

    pub(super) fn voice_command_quietly(&mut self, command: voice::Command) -> Vec<Effect> {
        if let voice::Command::FakeDeafen(enabled) = command {
            if enabled && self.fake_deafen_plugin_disabled {
                return vec![];
            }
            self.fake_deafen_desired = Some(enabled);
        }
        if let voice::Command::AddStream(request) = &command {
            if self.discord_generation() != request.account_generation
                || self.state.voice.room.as_deref() != Some(request.room.as_str())
            {
                return vec![];
            }
            if !self.state.can_join_voice(&request.room) {
                if self.state.voice.active() {
                    self.state.voice.report_error(Some(
                        crate::clock::tr(
                            "You don't have permission to watch streams here right now.",
                            "Сейчас нет прав или подключения для просмотра стрима в этом канале.",
                        )
                        .into(),
                    ));
                }
                return vec![];
            }
            if request.is_already_watched(&self.state.voice) {
                return vec![];
            }
            if !request.valid(&self.state.voice) {
                let message = if request.replace.is_some() {
                    crate::clock::tr(
                        "The stream list changed — try adding the stream again.",
                        "Список стримов изменился — попробуйте добавить стрим снова.",
                    )
                } else if self.state.voice.watching.len() >= 4 {
                    crate::clock::tr(
                        "Maximum of 4 remote streams reached. Choose one to replace.",
                        "Достигнут лимит из 4 чужих стримов. Выберите, какой заменить.",
                    )
                } else {
                    crate::clock::tr(
                        "That stream is no longer available.",
                        "Эта трансляция больше недоступна.",
                    )
                };
                self.state.voice.report_error(Some(message.into()));
                return vec![];
            }
        }
        if let voice::Command::SaveClip { user, .. } = &command {
            if user.is_empty() {
                self.state.voice.report_clip_failed(
                    String::new(),
                    crate::clock::tr(
                        "Select a stream before saving a clip.",
                        "Выберите стрим перед сохранением клипа.",
                    )
                    .into(),
                );
                return vec![];
            }
            if self.state.preview {
                self.state.voice.report_clip_failed(
                    user.clone(),
                    crate::clock::tr(
                        "Saving clips is not available in preview mode.",
                        "Сохранение клипов недоступно в режиме предпросмотра.",
                    )
                    .into(),
                );
                return vec![];
            }
        }
        if matches!(command, voice::Command::Leave) {
            self.reset_call_intent();
            self.fake_deafen_desired = None;
        }
        if !self.state.preview {
            return vec![Effect::Backend(Command::Voice(command))];
        }
        let before = self.state.voice.clone();
        match command {
            voice::Command::Join(id) => {
                if let Some(room) = self
                    .state
                    .rooms
                    .iter()
                    .find(|room| room.id == id && room.voice)
                {
                    self.state.voice = voice::State {
                        phase: Phase::Connected,
                        room: Some(id),
                        name: room.name.clone(),
                        participants: vec![voice::Participant {
                            id: "preview-you".into(),
                            user: "You".into(),
                            person: "preview-you".into(),
                            local: true,
                            muted: true,
                            deafened: false,
                            server_muted: false,
                            server_deafened: false,
                            speaking: false,
                            connected: true,
                            problem: None,
                            avatar: None,
                            color: None,
                            streaming: false,
                            video: None,
                        }],
                        can_film: true,
                        ..self.preview_voice()
                    };
                }
            }
            voice::Command::Leave => {
                let filming = self.state.voice.camera_phase != voice::CameraPhase::Off;
                self.state.voice = self.preview_voice();
                if filming {
                    let mut effects = call_sounds(&before, &self.state.voice);
                    effects.push(Effect::PreviewCamera(None));
                    return effects;
                }
            }
            voice::Command::Video(on) if self.state.voice.active() => {
                let feed = on.then(crate::picture::Feed::new);
                for person in &mut self.state.voice.participants {
                    if person.local {
                        person.video = feed.clone();
                    }
                }
                self.state.voice.camera_phase = if on {
                    voice::CameraPhase::On
                } else {
                    voice::CameraPhase::Off
                };
                let camera = self.state.voice.camera.clone();
                return vec![Effect::PreviewCamera(feed.map(|feed| (camera, feed)))];
            }
            voice::Command::Devices => return vec![Effect::ListDevices],
            voice::Command::Microphone(id) => self.state.voice.microphone = Some(id),
            voice::Command::Speaker(id) => self.state.voice.speaker = Some(id),
            voice::Command::Camera(id) => self.state.voice.camera = Some(id),
            voice::Command::Mute(muted) => {
                if !muted {
                    self.state.voice.deafened = false;
                    self.state.voice.muted_before_deafen = false;
                } else if self.state.voice.deafened {
                    self.state.voice.muted_before_deafen = true;
                }
                self.state.voice.muted = muted;
            }
            voice::Command::Deafen(deafened) => {
                if deafened {
                    if !self.state.voice.deafened {
                        self.state.voice.muted_before_deafen = self.state.voice.muted;
                    }
                    self.state.voice.fake_deafen = false;
                    self.state.voice.deafened = true;
                    self.state.voice.muted = true;
                } else {
                    let should_unmute =
                        self.state.voice.deafened && !self.state.voice.muted_before_deafen;
                    self.state.voice.deafened = false;
                    self.state.voice.muted_before_deafen = false;
                    if should_unmute {
                        self.state.voice.muted = false;
                    }
                }
            }
            voice::Command::DeafenOnJoin { muted_before } => {
                self.state.voice.muted_before_deafen = muted_before;
                self.state.voice.fake_deafen = false;
                self.state.voice.deafened = true;
                self.state.voice.muted = true;
            }
            voice::Command::FakeDeafen(enabled) => {
                self.state.voice.fake_deafen = enabled;
                if enabled && self.state.voice.deafened {
                    self.state.voice.deafened = false;
                }
                self.fake_deafen_desired = None;
            }
            voice::Command::HideStreamPreview(hide) => {
                #[cfg(feature = "discord")]
                crate::stream_worker::set_hide_stream_preview(hide);
                #[cfg(not(feature = "discord"))]
                let _ = hide;
            }
            _ => {}
        }
        for participant in &mut self.state.voice.participants {
            participant.muted = self.state.voice.muted;
            participant.deafened = self.state.voice.deafened;
        }
        call_sounds(&before, &self.state.voice)
    }
}

#[cfg(test)]
mod stage4_call_tests {
    use super::*;

    fn dm_room(id: &str, streaming_user: Option<&str>) -> Arc<ChatRoom> {
        let mut r = crate::application::preview::preview_room(id, "DM Call", false, 0);
        r.direct = true;
        r.encrypted = true;
        r.capabilities.dm_calls = true;
        if let Some(u) = streaming_user {
            r.people.push(chat::VoicePerson {
                id: u.into(),
                name: "Streamer".into(),
                avatar: None,
                color: None,
                muted: false,
                deafened: false,
                server_muted: false,
                server_deafened: false,
                streaming: true,
                video: false,
                elsewhere: false,
            });
        }
        Arc::new(r)
    }

    fn connected_voice(room: &str, user_streaming: Option<&str>) -> voice::State {
        let mut participants = vec![voice::Participant {
            id: "me".into(),
            user: "Me".into(),
            person: "me".into(),
            local: true,
            muted: false,
            deafened: false,
            server_muted: false,
            server_deafened: false,
            speaking: false,
            connected: true,
            problem: None,
            streaming: false,
            video: None,
            avatar: None,
            color: None,
        }];
        if let Some(u) = user_streaming {
            participants.push(voice::Participant {
                id: u.into(),
                user: "Streamer".into(),
                person: u.into(),
                local: false,
                muted: false,
                deafened: false,
                server_muted: false,
                server_deafened: false,
                speaking: false,
                connected: true,
                problem: None,
                streaming: true,
                video: None,
                avatar: None,
                color: None,
            });
        }
        voice::State {
            phase: Phase::Connected,
            room: Some(room.into()),
            name: "DM".into(),
            participants,
            can_film: true,
            ..Default::default()
        }
    }

    #[test]
    fn declining_a_group_call_restores_the_normal_list_while_others_stay() {
        let mut app = Application::default();
        let id = "discord:@me:1";
        let mut group = dm_room(id, Some("peer"));
        Arc::make_mut(&mut group).members = 4;
        Arc::make_mut(&mut group).incoming = true;
        app.state.rooms.push(group);
        app.state.selected = Some(id.into());
        assert_eq!(app.state.call_member_list(), Some(false));
        assert!(app.state.set_call_member_list(true));
        app.dispatch(Action::DeclineCall(id.into()));
        assert_eq!(app.state.call_member_list(), None);
        Arc::make_mut(&mut app.state.rooms[0]).incoming = false;
        assert_eq!(app.state.call_member_list(), None);
        assert!(!app.state.set_call_member_list(false));
        Arc::make_mut(&mut app.state.rooms[0]).people.clear();
        assert_eq!(app.state.call_member_list(), None);
        Arc::make_mut(&mut app.state.rooms[0]).incoming = true;
        assert_eq!(app.state.call_member_list(), Some(false));
    }

    #[test]
    fn member_choice_and_ringing_are_scoped_to_each_active_group_call() {
        let mut state = AppState::default();
        let id = "discord:@me:1";
        let mut group = dm_room(id, None);
        let room = Arc::make_mut(&mut group);
        room.members = 4;
        room.incoming = true;
        room.ringing.push(chat::VoicePerson {
            id: "peer".into(),
            ..Default::default()
        });
        state.rooms.push(group);
        state.rooms.push(dm_room("other", None));
        state.selected = Some(id.into());
        assert_eq!(state.call_member_list(), Some(false));
        assert!(state.set_call_member_list(true));
        state.voice = connected_voice(id, Some("peer"));
        Arc::make_mut(&mut state.rooms[0]).incoming = false;
        assert_eq!(state.call_member_list(), Some(true));
        let mut peer = state.voice.participants[1].clone();
        assert!(!state.is_ringing_participant(&peer));
        peer.connected = false;
        assert!(state.is_ringing_participant(&peer));
        peer.local = true;
        assert!(!state.is_ringing_participant(&peer));
        peer.local = false;
        Arc::make_mut(&mut state.rooms[0]).ringing.clear();
        assert!(!state.is_ringing_participant(&peer));
        state.selected = Some("other".into());
        assert_eq!(state.call_member_list(), None);
        assert!(!state.set_call_member_list(false));
        state.selected = Some(id.into());
        assert_eq!(state.call_member_list(), Some(true));
        state.voice = Default::default();
        assert_eq!(state.call_member_list(), None);
        state.voice = connected_voice(id, None);
        assert_eq!(state.call_member_list(), Some(false));
    }

    #[test]
    fn video_call_switch_preserves_pending_camera_on_confirm_and_clears_on_cancel() {
        let mut app = Application::default();
        app.state.discord_user = Some("me".into());
        app.state.discord_online = true;
        app.state.rooms.push(dm_room("discord:@me:1", None));
        app.state.rooms.push(dm_room("discord:@me:2", None));
        app.state.voice = connected_voice("discord:@me:1", None);

        // Request video call in room 2 while already in room 1 -> asks switch confirmation.
        let effects = app.dispatch(Action::StartVideoCall("discord:@me:2".into()));
        assert!(effects.is_empty());
        assert_eq!(app.state.switch_voice.as_deref(), Some("discord:@me:2"));
        assert_eq!(app.state.pending_camera.as_deref(), Some("discord:@me:2"));

        // Confirming switch leaves room 1, joins room 2, and preserves pending_camera!
        let confirmed = app.dispatch(Action::ConfirmVoiceSwitch);
        assert!(
            confirmed
                .iter()
                .any(|e| matches!(e, Effect::Backend(Command::Voice(voice::Command::Leave))))
        );
        assert!(confirmed.iter().any(|e| matches!(
            e,
            Effect::Backend(Command::Voice(voice::Command::Join(r))) if r == "discord:@me:2"
        )));
        assert_eq!(
            app.state.pending_camera.as_deref(),
            Some("discord:@me:2"),
            "pending_camera must survive Leave during confirmed call switch"
        );

        // Once connected to room 2, camera turns on exactly once.
        let on_conn = app.apply(Event::Voice(connected_voice("discord:@me:2", None)));
        assert!(on_conn.iter().any(|e| matches!(
            e,
            Effect::Backend(Command::Voice(voice::Command::Video(true)))
        )));
        assert!(app.state.pending_camera.is_none());

        // Cancelling a switch clears pending_camera so camera never turns on unexpectedly.
        app.dispatch(Action::StartVideoCall("discord:@me:1".into()));
        assert_eq!(app.state.pending_camera.as_deref(), Some("discord:@me:1"));
        app.dispatch(Action::CancelVoiceSwitch);
        assert!(app.state.switch_voice.is_none());
        assert!(app.state.pending_camera.is_none());

        // Declining a ringing call clears any pending watch/camera for that room.
        app.dispatch(Action::StartVideoCall("discord:@me:1".into()));
        assert_eq!(app.state.pending_camera.as_deref(), Some("discord:@me:1"));
        app.dispatch(Action::DeclineCall("discord:@me:1".into()));
        assert!(app.state.pending_camera.is_none());
        assert!(app.state.switch_voice.is_none());
    }

    #[test]
    fn watch_call_stream_from_invite_joins_and_watches_once_and_handles_switch_and_stream_end() {
        let mut app = Application::default();
        app.state.discord_user = Some("me".into());
        app.state.discord_online = true;
        app.state.rooms.push(dm_room("discord:@me:1", None));
        app.state.rooms.push(dm_room("discord:@me:2", Some("bob")));

        // 1. Not in a call -> WatchCallStream joins room 2 and sets pending_watch.
        let join = app.dispatch(Action::WatchCallStream {
            room: "discord:@me:2".into(),
            user: "bob".into(),
        });
        assert!(join.iter().any(|e| matches!(
            e,
            Effect::Backend(Command::Voice(voice::Command::Join(r))) if r == "discord:@me:2"
        )));
        assert_eq!(
            app.state.pending_watch,
            Some(("discord:@me:2".into(), "bob".into()))
        );

        // 2. Connects with bob streaming -> watches bob exactly once.
        let watch = app.apply(Event::Voice(connected_voice("discord:@me:2", Some("bob"))));
        assert_eq!(
            watch
                .iter()
                .filter(|e| matches!(
                    e,
                    Effect::Backend(Command::Voice(voice::Command::Watch(u))) if u == "bob"
                ))
                .count(),
            1
        );
        assert!(app.state.pending_watch.is_none());

        // 3. While in room 1, clicking WatchCallStream on room 2 triggers switch confirmation.
        app.state.voice = connected_voice("discord:@me:1", None);
        assert!(
            app.dispatch(Action::WatchCallStream {
                room: "discord:@me:2".into(),
                user: "bob".into(),
            })
            .is_empty()
        );
        assert_eq!(app.state.switch_voice.as_deref(), Some("discord:@me:2"));
        assert_eq!(
            app.state.pending_watch,
            Some(("discord:@me:2".into(), "bob".into()))
        );
        // Confirm -> joins room 2; if bob stopped streaming before connect, no Watch command fires.
        app.dispatch(Action::ConfirmVoiceSwitch);
        let ended = app.apply(Event::Voice(connected_voice("discord:@me:2", None)));
        assert!(
            !ended
                .iter()
                .any(|e| matches!(e, Effect::Backend(Command::Voice(voice::Command::Watch(_)))))
        );
    }
    #[test]
    fn watch_intent_waits_for_the_snapshot_but_never_follows_a_restart() {
        let mut app = Application::default();
        app.state.discord_user = Some("me".into());
        app.state.discord_online = true;
        let id = "discord:@me:2";
        app.state.rooms.push(dm_room(id, Some("bob")));
        let watch = || Action::WatchCallStream {
            room: id.into(),
            user: "bob".into(),
        };
        let live = || connected_voice(id, Some("bob"));
        app.dispatch(watch());
        app.apply(Event::Voice(connected_voice(id, None)));
        assert!(app.state.pending_watch.is_some());
        let mut stopped = live();
        stopped.participants[1].streaming = false;
        app.apply(Event::Voice(stopped));
        assert!(app.state.pending_watch.is_none());
        assert!(
            !app.apply(Event::Voice(live()))
                .iter()
                .any(|e| matches!(e, Effect::Backend(Command::Voice(voice::Command::Watch(_)))))
        );
        app.state.voice = voice::State::default();
        app.dispatch(watch());
        app.call_intent.as_mut().unwrap().started -= std::time::Duration::from_secs(31);
        assert!(
            !app.apply(Event::Voice(live()))
                .iter()
                .any(|e| matches!(e, Effect::Backend(Command::Voice(voice::Command::Watch(_)))))
        );
        assert!(app.state.pending_watch.is_none());
    }
}
