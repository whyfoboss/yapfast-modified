//! Joining a Discord server by an invite and completing membership
//! verification (rules screening / application form).

use super::*;
use crate::chat::{
    InvitePreview, JoinError, JoinOutcome, VerificationFieldKind, VerificationForm,
    VerificationStatus,
};

/// The Join a Server dialog, while it's open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JoinDialog {
    /// The code of the invite looked up or shown.
    pub code: Option<String>,
    /// What the invite shows, once Discord answered.
    pub preview: Option<InvitePreview>,
    /// This account is in the server already, so the dialog opens it.
    pub member: bool,
    /// A clicked invite link opened the dialog, which then has no field.
    pub from_link: bool,
    pub resolving: bool,
    pub joining: bool,
    /// Official `https://discord.com/invite/{code}` URL when Discord asks for
    /// a captcha before joining.
    pub captcha: Option<String>,
    /// Official `https://discord.com/invite/{code}` fallback URL when Discord
    /// refuses the API join (e.g. error 10008 or account verification).
    pub browser_fallback: Option<String>,
    pub error: Option<String>,
}

/// The in-app Membership Verification (rules screening / application) dialog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerificationDialog {
    /// Server id (`"discord:<guild>"`).
    pub server: String,
    /// Raw Discord guild id.
    pub guild: String,
    /// Server display name and icon for the dialog header.
    pub name: String,
    pub icon: Option<String>,
    /// Target channel room id to open once approved (if known), and whether
    /// it is a voice channel to join on approval.
    pub room: Option<String>,
    pub voice: bool,
    /// Invite code used to join, if opened immediately after accepting an invite.
    pub invite_code: Option<String>,
    /// True while loading the form from Discord.
    pub loading: bool,
    /// True while submitting the filled form to Discord.
    pub submitting: bool,
    /// Loaded verification form, if any.
    pub form: Option<VerificationForm>,
    /// True once Discord accepted the application for moderator review (`SUBMITTED`).
    pub submitted: bool,
    /// True when the form contains a field type Yapfast does not render natively.
    pub unsupported: bool,
    /// Official Discord web URL fallback for completing screening in browser.
    pub fallback_url: String,
    /// Load or submission error.
    pub error: Option<String>,
    /// Whether a gateway snapshot has observed `pending == true` for this server,
    /// so we only auto-close when `GUILD_MEMBER_UPDATE` transitions `pending` to `false`.
    pub saw_pending: bool,
}

impl VerificationDialog {
    pub fn can_submit(&self) -> bool {
        !self.loading
            && !self.submitting
            && !self.submitted
            && !self.unsupported
            && self.form.as_ref().is_some_and(VerificationForm::can_submit)
    }
}

impl Application {
    /// Opens Join a Server, empty; nothing without a linked Discord account.
    pub(super) fn open_join(&mut self) -> Vec<Effect> {
        if self.state.discord_online || self.state.preview {
            self.state.join = Some(JoinDialog::default());
        }
        vec![]
    }

    /// Looks up the invite in what someone typed or pasted into Join a
    /// Server.
    pub(super) fn find_invite(&mut self, typed: String) -> Vec<Effect> {
        let Some(join) = self.state.join.as_mut().filter(|join| !join.joining) else {
            return vec![];
        };
        let Some(code) = typed_code(&typed) else {
            join.error = Some(
                crate::clock::tr(
                    "Paste an invite link, such as https://discord.gg/yapfast.",
                    "Вставьте ссылку-приглашение, например https://discord.gg/yapfast.",
                )
                .into(),
            );
            return vec![];
        };
        *join = JoinDialog {
            code: Some(code.clone()),
            resolving: true,
            ..JoinDialog::default()
        };
        self.resolve(code, Some(typed))
    }

    /// Opens the dialog for a clicked invite link, by its code, and looks
    /// the invite up.
    pub(super) fn open_invite_link(&mut self, code: String) -> Vec<Effect> {
        if !self.state.discord_online && !self.state.preview {
            return vec![];
        }
        self.state.join = Some(JoinDialog {
            code: Some(code.clone()),
            from_link: true,
            resolving: true,
            ..JoinDialog::default()
        });
        self.resolve(code, None)
    }

    fn resolve(&self, code: String, typed: Option<String>) -> Vec<Effect> {
        if self.state.preview {
            return vec![];
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::ResolveInvite { code, typed },
        ))]
    }

    pub(super) fn invite_resolved(
        &mut self,
        code: String,
        result: Result<InvitePreview, String>,
    ) -> Vec<Effect> {
        let Some(join) = self
            .state
            .join
            .as_mut()
            .filter(|join| join.resolving && join.code.as_ref() == Some(&code))
        else {
            return vec![];
        };
        join.resolving = false;
        let preview = match result {
            Ok(preview) => preview,
            Err(error) => {
                join.error = Some(error);
                return vec![];
            }
        };
        join.member = self
            .state
            .servers
            .iter()
            .any(|server| server.id == preview.server);
        // A clicked link to a server this account is in goes there, as in
        // Discord.
        if join.member && join.from_link {
            return self.open_joined(&preview.server, preview.room, preview.voice);
        }
        join.preview = Some(preview);
        vec![]
    }

    /// Joins by the invite the dialog shows, or opens its server for a
    /// member.
    pub(super) fn join_server(&mut self) -> Vec<Effect> {
        let Some(join) = self
            .state
            .join
            .as_mut()
            .filter(|join| !join.joining && join.captcha.is_none())
        else {
            return vec![];
        };
        let Some(preview) = join.preview.clone() else {
            return vec![];
        };
        if join.member {
            return self.open_joined(&preview.server, preview.room, preview.voice);
        }
        if self.state.preview {
            return vec![];
        }
        join.joining = true;
        join.error = None;
        join.browser_fallback = None;
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::JoinServer {
                preview: Box::new(preview),
                from_link: join.from_link,
            },
        ))]
    }

    /// Opens the official Discord invite page in the browser when Discord
    /// demanded a captcha or refused the API join with a browser fallback.
    pub(super) fn open_join_captcha(&self) -> Vec<Effect> {
        let Some(join) = self.state.join.as_ref() else {
            return vec![];
        };
        let url = join
            .captcha
            .as_ref()
            .or(join.browser_fallback.as_ref())
            .cloned();
        match url {
            Some(page) => vec![Effect::OpenPage(page)],
            None => vec![],
        }
    }

    pub(super) fn server_joined(
        &mut self,
        code: String,
        result: Result<JoinOutcome, JoinError>,
    ) -> Vec<Effect> {
        let Some(join) = self
            .state
            .join
            .as_mut()
            .filter(|join| join.joining && join.code.as_ref() == Some(&code))
        else {
            return vec![];
        };
        join.joining = false;
        join.captcha = None;
        join.browser_fallback = None;
        let preview = join.preview.clone();
        match result {
            Ok(JoinOutcome::CaptchaRequired) => {
                join.captcha = Some(format!("https://discord.com/invite/{code}"));
                join.error = None;
                if let Some(preview) = preview {
                    self.pending_open = Some(preview.room);
                    self.pending_call = preview.voice;
                }
                vec![]
            }
            Ok(JoinOutcome::Joined(joined)) => {
                let voice = preview
                    .as_ref()
                    .is_some_and(|p| p.voice && p.room == joined.room);
                if joined.form {
                    let guild = discord::parse_room(&joined.room)
                        .map(|(guild, _)| guild.to_owned())
                        .or_else(|| joined.server.strip_prefix("discord:").map(str::to_owned))
                        .unwrap_or_default();
                    let fallback_url = match discord::parse_room(&joined.room) {
                        Some((g, c)) => format!("https://discord.com/channels/{g}/{c}"),
                        None if !guild.is_empty() => {
                            format!("https://discord.com/channels/{guild}")
                        }
                        None => format!("https://discord.com/invite/{code}"),
                    };
                    let (name, icon) = preview
                        .map(|p| (p.name, p.icon))
                        .unwrap_or_else(|| (guild.clone(), None));
                    self.state.join = None;
                    self.pending_open = Some(joined.room.clone());
                    self.pending_call = voice;
                    let saw_pending = self
                        .state
                        .servers
                        .iter()
                        .any(|s| s.id == joined.server && s.pending);
                    self.state.verification = Some(VerificationDialog {
                        server: joined.server,
                        guild: guild.clone(),
                        name,
                        icon,
                        room: Some(joined.room),
                        voice,
                        invite_code: Some(code.clone()),
                        loading: true,
                        fallback_url,
                        saw_pending,
                        ..VerificationDialog::default()
                    });
                    return vec![Effect::Backend(Command::Discord(
                        DiscordCommand::LoadVerificationForm {
                            guild,
                            invite_code: Some(code),
                        },
                    ))];
                }
                self.open_joined(&joined.server, joined.room, voice)
            }
            Err(error) => {
                join.error = Some(error.message);
                if error.open_browser {
                    join.browser_fallback = Some(format!("https://discord.com/invite/{code}"));
                    if let Some(preview) = preview {
                        self.pending_open = Some(preview.room);
                        self.pending_call = preview.voice;
                    }
                }
                vec![]
            }
        }
    }

    /// Opens the in-app membership verification form for a pending server
    /// (for example from the composer banner).
    pub(super) fn open_verification_form(&mut self, server_id: String) -> Vec<Effect> {
        let Some(guild) = server_id.strip_prefix("discord:").map(str::to_owned) else {
            return vec![];
        };
        let Some(server) = self
            .state
            .servers
            .iter()
            .find(|server| server.id == server_id)
            .cloned()
        else {
            return vec![];
        };
        let room = self
            .state
            .selected
            .as_ref()
            .filter(|selected| server.channels.contains(selected))
            .cloned()
            .or_else(|| server.channels.first().cloned());
        let fallback_url = room
            .as_deref()
            .and_then(discord::parse_room)
            .map(|(g, c)| format!("https://discord.com/channels/{g}/{c}"))
            .unwrap_or_else(|| format!("https://discord.com/channels/{guild}"));
        self.state.verification = Some(VerificationDialog {
            server: server.id.clone(),
            guild: guild.clone(),
            name: server.name.clone(),
            icon: server.icon.clone(),
            room,
            invite_code: None,
            loading: !self.state.preview,
            fallback_url,
            saw_pending: server.pending,
            ..VerificationDialog::default()
        });
        if self.state.preview {
            return vec![];
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::LoadVerificationForm {
                guild,
                invite_code: None,
            },
        ))]
    }

    /// Retries loading the verification form after a load error.
    pub(super) fn reload_verification_form(&mut self) -> Vec<Effect> {
        let Some(dialog) = self.state.verification.as_mut() else {
            return vec![];
        };
        if dialog.loading || dialog.submitting {
            return vec![];
        }
        dialog.loading = true;
        dialog.error = None;
        dialog.unsupported = false;
        let guild = dialog.guild.clone();
        let invite_code = dialog.invite_code.clone();
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::LoadVerificationForm { guild, invite_code },
        ))]
    }

    pub(super) fn set_verification_terms(&mut self, index: usize, agreed: bool) -> Vec<Effect> {
        let Some(field) = self
            .state
            .verification
            .as_mut()
            .filter(|d| !d.submitting && !d.submitted)
            .and_then(|d| d.form.as_mut())
            .and_then(|f| f.fields.get_mut(index))
        else {
            return vec![];
        };
        if let VerificationFieldKind::Terms { response, .. } = &mut field.kind {
            *response = agreed;
        }
        vec![]
    }

    pub(super) fn set_verification_text(&mut self, index: usize, text: String) -> Vec<Effect> {
        let Some(field) = self
            .state
            .verification
            .as_mut()
            .filter(|d| !d.submitting && !d.submitted)
            .and_then(|d| d.form.as_mut())
            .and_then(|f| f.fields.get_mut(index))
        else {
            return vec![];
        };
        match &mut field.kind {
            VerificationFieldKind::TextInput { response, .. }
            | VerificationFieldKind::Paragraph { response, .. } => {
                *response = text;
            }
            _ => {}
        }
        vec![]
    }

    pub(super) fn set_verification_choice(&mut self, index: usize, choice: usize) -> Vec<Effect> {
        let Some(field) = self
            .state
            .verification
            .as_mut()
            .filter(|d| !d.submitting && !d.submitted)
            .and_then(|d| d.form.as_mut())
            .and_then(|f| f.fields.get_mut(index))
        else {
            return vec![];
        };
        if let VerificationFieldKind::MultipleChoice {
            choices, response, ..
        } = &mut field.kind
            && choice < choices.len()
        {
            *response = Some(choice);
        }
        vec![]
    }

    pub(super) fn submit_verification_form(&mut self) -> Vec<Effect> {
        let Some(dialog) = self.state.verification.as_mut() else {
            return vec![];
        };
        if !dialog.can_submit() {
            return vec![];
        }
        let Some(form) = dialog.form.clone() else {
            return vec![];
        };
        let guild = dialog.guild.clone();
        dialog.submitting = true;
        dialog.error = None;
        if self.state.preview {
            return vec![];
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::SubmitVerificationForm {
                guild,
                form: Box::new(form),
            },
        ))]
    }

    pub(super) fn open_verification_in_browser(&self) -> Vec<Effect> {
        match self.state.verification.as_ref() {
            Some(dialog) if !dialog.fallback_url.is_empty() => {
                vec![Effect::OpenPage(dialog.fallback_url.clone())]
            }
            _ => vec![],
        }
    }

    pub(super) fn verification_form_loaded(
        &mut self,
        guild: String,
        result: Result<VerificationForm, String>,
    ) -> Vec<Effect> {
        let Some(dialog) = self
            .state
            .verification
            .as_mut()
            .filter(|d| d.guild == guild)
        else {
            return vec![];
        };
        dialog.loading = false;
        match result {
            Ok(form) => {
                dialog.error = None;
                if form.fields.is_empty() {
                    let server = dialog.server.clone();
                    let room = dialog.room.clone();
                    let voice = dialog.voice;
                    self.state.verification = None;
                    return match room {
                        Some(room) => self.open_joined(&server, room, voice),
                        None => vec![],
                    };
                }
                dialog.unsupported = form.has_unsupported();
                dialog.form = Some(form);
            }
            Err(error) => {
                dialog.error = Some(error);
            }
        }
        vec![]
    }

    pub(super) fn verification_submitted(
        &mut self,
        guild: String,
        result: Result<VerificationStatus, String>,
    ) -> Vec<Effect> {
        let Some(dialog) = self
            .state
            .verification
            .as_mut()
            .filter(|d| d.guild == guild)
        else {
            return vec![];
        };
        dialog.submitting = false;
        match result {
            Ok(VerificationStatus::Approved) => {
                let server = dialog.server.clone();
                let room = dialog.room.clone();
                let voice = dialog.voice;
                self.state.verification = None;
                // Clear pending optimistically until GUILD_MEMBER_UPDATE arrives.
                for listed in &mut self.state.servers {
                    if listed.id == server && listed.pending {
                        Arc::make_mut(listed).pending = false;
                    }
                }
                match room {
                    Some(room) => self.open_joined(&server, room, voice),
                    None => vec![],
                }
            }
            Ok(VerificationStatus::Submitted) => {
                dialog.submitted = true;
                dialog.error = None;
                vec![]
            }
            Err(error) => {
                dialog.error = Some(error);
                vec![]
            }
        }
    }

    /// Reconciles an open join/verification dialog with fresh server state from
    /// a Discord gateway snapshot (`GUILD_CREATE` / `GUILD_MEMBER_UPDATE`).
    pub(super) fn sync_join_and_verification_after_snapshot(&mut self) -> Vec<Effect> {
        // If the user finished joining via browser after captcha/fallback and
        // GUILD_CREATE listed the server, close JoinDialog automatically.
        let joined_in_browser = self.state.join.as_ref().is_some_and(|join| {
            (join.captcha.is_some() || join.browser_fallback.is_some())
                && join.preview.as_ref().is_some_and(|preview| {
                    self.state
                        .servers
                        .iter()
                        .any(|server| server.id == preview.server)
                })
        });
        if joined_in_browser {
            self.state.join = None;
        }

        // Track `pending` on the open verification dialog; if a server was
        // pending (or submitted) and GUILD_MEMBER_UPDATE cleared `pending`,
        // close the dialog and open the target channel.
        if let Some(dialog) = self.state.verification.as_mut()
            && let Some(server) = self
                .state
                .servers
                .iter()
                .find(|server| server.id == dialog.server)
        {
            if server.pending {
                dialog.saw_pending = true;
            } else if dialog.saw_pending || dialog.submitted {
                let server_id = dialog.server.clone();
                let room = dialog.room.clone();
                let voice = dialog.voice;
                self.state.verification = None;
                if let Some(room) = room {
                    let already_there = self.state.selected.as_ref() == Some(&room);
                    if !already_there {
                        return self.open_joined(&server_id, room, voice);
                    }
                }
            }
        }
        vec![]
    }

    /// Closes the dialog and opens the invite's channel, now or once it
    /// lists, or else its server. For a voice channel, also joins it via
    /// [`Action::RequestJoinVoice`], keeping switch-call confirmation and
    /// permission checks.
    pub(super) fn open_joined(&mut self, server: &str, room: String, voice: bool) -> Vec<Effect> {
        self.state.join = None;
        if let Some(listed) = self.state.rooms.iter().find(|listed| listed.id == room) {
            let join_voice = voice || listed.voice;
            let mut effects = self.dispatch(Action::Open(room.clone()));
            if join_voice {
                effects.extend(self.dispatch(Action::RequestJoinVoice(room)));
            }
            return effects;
        }
        if self.state.servers.iter().any(|listed| listed.id == server) {
            self.state.notice = Some(
                crate::clock::tr(
                    "You don't have access to that channel.",
                    "У вас нет доступа к этому каналу.",
                )
                .into(),
            );
            return self.dispatch(Action::Navigate(Navigation::Server(server.to_owned())));
        }
        self.pending_open = Some(room);
        self.pending_call = voice;
        vec![]
    }
}

/// The invite code in what someone typed, as Discord reads it.
fn typed_code(typed: &str) -> Option<String> {
    #[cfg(feature = "discord")]
    {
        yapfast_discord::invite::typed_code(typed).map(str::to_owned)
    }
    #[cfg(not(feature = "discord"))]
    {
        let _ = typed;
        None
    }
}
