//! Shared client behavior. UI adapters dispatch actions and render the resulting state.
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use crate::{
    chat::{
        self, ChatMember, ChatMessage, ChatRoom, ChatServer, Command, Contact, DiscordCommand,
        Event, ForwardFailure, MentionGroup, Picture, Profile, ProfileRole, Reaction, Reacts,
        Reply, Role,
    },
    discord,
    mention::{self, Candidate, Target},
    network::Network,
    voice::{self, JoinSound, Phase},
};

#[cfg(feature = "discord")]
pub mod account_settings;
mod activity_panel;
mod arrange;
mod aside;
mod browse;
mod calls;
mod channel_settings;
mod commands;
mod compose;
mod cosmetics;
mod discord_account;
mod ephemeral;
mod export;
mod forum;
mod gifs;
mod gift;
mod header;
mod interactions;
mod join;
mod members;
mod messages;
mod mfa;
mod new_post;
mod oauth;
mod place_search;
mod places;
mod polls;
mod preview;
mod profile_editor;
mod profiles;
mod reactions;
mod report;
mod rooms;
mod scheduled_event;
mod server;
mod server_settings;
mod session;
mod slash;
mod stickers;
mod threads;
mod translate;

pub use arrange::{Landing, MoveSync};
pub use browse::{BrowseChannels, BrowsedChannel, BrowsedKind};
pub use channel_settings::{
    ChannelInput, ChannelSection, ChannelSettingsScreen, OverwriteConfirm, OverwriteRules,
    OverwriteState, Overwrites, channel_groups, channel_permission,
};
pub use commands::{AppCommands, CommandTarget, SlashCommand};
pub use cosmetics::Cosmetics;
pub use forum::{ForumInfo, ForumPost, ForumPosts, ForumView};
pub use gifs::{AskedPicture, GifPicker, GifPicture, GifView};
pub use gift::GiftDialog;
pub use interactions::{InteractionModal, Interactions, ModalField, SelectChoice, SelectMenu};
pub use join::{JoinDialog, VerificationDialog};
pub use members::{BAN_HISTORY, RoleChoice, TIMEOUT_TIMES};
#[cfg(all(feature = "discord", any(test, feature = "test-fixtures")))]
pub use members::{member_server, with_clubs};
pub use mfa::MfaPrompt;
pub use new_post::{NewPost, POST_TAGS, POST_TITLE_LIMIT};
pub use oauth::OAuthDialog;
pub use place_search::Place;
pub use places::{
    ChannelAsk, ChannelDialog, INVITE_AGES, INVITE_USES, InviteDialog, LeaveDialog, ListedCategory,
    SLOWMODES,
};
pub use polls::{
    ANSWER_LIMIT, DraftAnswer, POLL_ANSWERS, POLL_HOURS, PollDraft, PollEdit, QUESTION_LIMIT,
};
pub use profile_editor::{
    BIO_LIMIT, NAME_LIMIT, PRONOUNS_LIMIT, PictureEdit, ProfileEditor, ProfileText,
};
pub use reactions::{ReactionTip, ReactionsWindow, TIP_PEOPLE};
pub use report::{ReportDialog, ReportPhase};
pub use rooms::{MUTE_TIMES, MenuChoice, network_id, network_link};
pub use scheduled_event::EventDialog;
pub use server_settings::{
    ADD_MEMBERS_LIMIT, AFK_TIMEOUTS, AUDIT_ACTIONS, AUDIT_PAGE, AddMembers, AuditInput, AuditKind,
    AuditLine, AuditLogPage, AuditRow, AuditSpan, AuditWords, BANS_BATCH, BANS_PER_PAGE, BOOSTED,
    BanInput, BansPage, BoostPage, DEFAULT_ROLE_COLOR, DESCRIPTION_LIMIT, DeleteAsk,
    EMOJI_NAME_LIMIT, EmojiInput, EmojiPage, EmojiUpload, EngagementPage, ExpressionRules,
    FILTER_ALL, HIGHEST_VERIFICATION, InviteInput, InvitesPage, LEVEL_BOOSTS, MEMBER_PAGE_SIZES,
    MEMBER_SORTS, MEMBERS_CHUNK, MemberInput, MembersPage, MfaRule, Ownership, OwnershipInput,
    PAUSE_HOURS, Page as SettingsPage, PermissionGroup, PermissionInfo, PermissionLock,
    ProfilePage, ROLE_COLORS, ROLE_NAME_LIMIT, ROLE_PERMISSIONS, RoleConfirm, RoleDraft, RoleInput,
    RoleLock, RoleRules, RoleTab, RolesPage, SETUP_TIPS, STICKER_DESCRIPTION_LIMIT,
    STICKER_NAME_LIMIT, SafetyChoice, SafetyPage, SecurityDraft, ServerSettings, SettingsChoice,
    SettingsText, SettingsToggle, StickerCard, StickerDraft, StickerInput, StickersPage,
    TransferAsk, WELCOME, WELCOME_STICKER, emoji_name,
};
pub use slash::{CommandDraft, CommandRow, OptionDraft};
pub use stickers::{FREQUENT_STICKERS, ServerStickers, StickerPicker, StickerPicture, StickerUse};
pub use threads::{
    NewThread, THREAD_NAME_LIMIT, ThreadFrom, ThreadList, ThreadSearch, ThreadSections,
    default_thread_name,
};

use calls::call_sounds;
use compose::has_markdown;
use preview::{preview_members, sample_actions};
use profiles::{dm_profile, keep_board, names_games, same_board};

/// How many people the composer suggests for an `@` word, and how many roles
/// and groups after them.
const MENTION_SUGGESTIONS: usize = 8;
const MENTION_GROUPS: usize = 4;

fn stopped_notice() -> &'static str {
    crate::clock::tr(
        "The connection has stopped. Restart Yapfast to restore your session.",
        "Соединение остановлено. Перезапустите Yapfast для восстановления сеанса.",
    )
}

/// Reactions offered before someone has used any, in order.
pub const DEFAULT_REACTIONS: [&str; 4] = ["👍", "❤️", "😂", "🎉"];

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Navigation {
    #[default]
    DirectMessages,
    Server(String),
}

/// The dialog for starting a DM, while it's open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewDm {
    pub query: String,
    /// Who each network found for the query.
    pub discord: Vec<Contact>,
    pub matrix: Vec<Contact>,
    /// A DM is starting.
    pub starting: bool,
    pub error: Option<String>,
}

/// Linking a Discord account by QR code or token, while it's under way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscordLink {
    /// Yapfast is asking Discord for a code.
    Starting,
    /// Discord is checking a pasted token.
    Checking,
    /// The code to scan, as the address it carries.
    Code(String),
    /// Someone scanned it, by their username, and confirms on their phone.
    Scanned(String),
    /// They confirmed, and Discord wants a captcha solved first, on the page
    /// at this address, open in the browser.
    Captcha(String),
    Failed(String),
}

/// The dialog that sends a friend request by Discord username.
#[derive(Clone, Debug, Default)]
pub struct AddFriend {
    pub sending: bool,
    /// The last request's outcome: who it went to, or why it didn't.
    pub outcome: Option<Result<String, String>>,
}

/// A dialog from a Discord DM's or member's menu about its person: writing
/// a note or a friend nickname, confirming an unfriending or a block, or in
/// a server, their nickname, a timeout, a kick or a ban.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersonDialog {
    pub user: String,
    /// Their name, as the DM or the server shows it.
    pub name: String,
    pub ask: PersonAsk,
    /// The note, nickname or reason as it stands; `None` while the note is
    /// on its way.
    pub text: Option<String>,
    pub saving: bool,
    pub error: Option<String>,
    /// The Discord server, by its server id, for a member's dialog.
    pub server: Option<String>,
    /// Which of a timeout's [`TIMEOUT_TIMES`], or of a ban's
    /// [`BAN_HISTORY`], is chosen.
    pub choice: usize,
}

/// What a [`PersonDialog`] asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersonAsk {
    /// Whether to start a call with them, unless told not to ask again.
    Call,
    Note,
    /// The nickname this account gives a friend.
    Nickname,
    Unfriend,
    Block,
    // A server member's, with [`Action::AskMember`].
    /// Their nickname in the server, this account's own included.
    ServerNickname,
    Timeout,
    Kick,
    Ban,
}

/// The dialog that sets the Discord custom status.
#[derive(Clone, Debug, Default)]
pub struct StatusEditor {
    pub saving: bool,
    pub error: Option<String>,
}

/// When a custom status clears itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearAfter {
    Never,
    Minutes(u32),
    /// At the next local midnight.
    Today,
}

impl ClearAfter {
    /// Unix milliseconds when it clears, from `now`.
    fn at(self, now: chrono::DateTime<chrono::Local>) -> Option<u64> {
        let at = match self {
            ClearAfter::Never => return None,
            ClearAfter::Minutes(minutes) => now + chrono::Duration::minutes(minutes.into()),
            ClearAfter::Today => now
                .date_naive()
                .succ_opt()?
                .and_hms_opt(0, 0, 0)?
                .and_local_timezone(chrono::Local)
                .earliest()?,
        };
        u64::try_from(at.timestamp_millis()).ok()
    }
}

impl NewDm {
    /// Everyone found, Discord's first.
    pub fn people(&self) -> impl Iterator<Item = &Contact> {
        self.discord.iter().chain(&self.matrix)
    }
}

/// A DM's pinned messages, while their list is open.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pins {
    pub room: String,
    /// The latest pinned first; `None` while they're on their way.
    pub messages: Option<Result<Vec<ChatMessage>, String>>,
}

/// How many messages one page of Discord search results holds.
pub const SEARCH_PAGE: u32 = 25;

/// Highest offset Discord's message search API accepts (`offset <= 9975`).
pub const SEARCH_MAX_OFFSET: u32 = 9_975;

/// Highest 1-based page reachable within Discord's search offset limit.
pub const SEARCH_MAX_PAGES: u32 = (SEARCH_MAX_OFFSET / SEARCH_PAGE) + 1;

/// Bounded LRU page cache capacity per active search query.
pub const SEARCH_PAGE_CACHE_CAP: usize = 5;

/// Read-only Alt-hover preview of a server text channel's latest few messages.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeekPreview {
    pub room: String,
    pub name: String,
    pub loading: bool,
    pub error: Option<String>,
    pub messages: Vec<ChatMessage>,
}

/// Active hover preview of a live Go Live stream in the voice channel list.
#[derive(Clone, Debug, Default)]
pub struct StreamPreview {
    pub room: String,
    pub user: String,
    pub loading: bool,
    pub unavailable: bool,
    pub picture: Option<Arc<Picture>>,
}

/// Bounded LRU cache capacity for Alt-hover channel peeks.
pub const PEEK_CACHE_CAP: usize = 8;

/// TTL (ms) before a cached channel peek refreshes from the server.
pub const PEEK_CACHE_TTL_MS: u64 = 30_000;

/// A search, while its results show: of a DM, or of a whole Discord server,
/// which stays open while its channels do. Holds strictly one page (`<= 25`)
/// of results plus a small bounded LRU cache of recently visited pages.
/// Typed validation / limit feedback for search page or `#N` result jumps.
/// Replaces fragile English string parsing (`strip_prefix`) in the UI layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchHint {
    #[default]
    None,
    PageRange {
        max: u32,
    },
    PageCap {
        cap: u32,
    },
    ResultRange {
        max: u32,
    },
    ResultCap {
        cap: u32,
    },
}

impl SearchHint {
    pub fn is_empty(self) -> bool {
        matches!(self, Self::None)
    }

    pub fn localized(self, ru: bool) -> String {
        match (self, ru) {
            (Self::None, _) => String::new(),
            (Self::PageRange { max }, false) => {
                format!("Enter a page from 1 to {max} (or #result)")
            }
            (Self::PageRange { max }, true) => {
                format!("Введите страницу от 1 до {max} (или #номер)")
            }
            (Self::PageCap { cap }, false) => format!("Discord supports pages 1 to {cap}"),
            (Self::PageCap { cap }, true) => format!("Discord поддерживает страницы от 1 до {cap}"),
            (Self::ResultRange { max }, false) => format!("Enter a result # from 1 to {max}"),
            (Self::ResultRange { max }, true) => {
                format!("Введите номер результата от 1 до {max}")
            }
            (Self::ResultCap { cap }, false) => format!("Discord supports results 1 to {cap}"),
            (Self::ResultCap { cap }, true) => {
                format!("Discord поддерживает результаты от 1 до {cap}")
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Search {
    /// Where it looks: a DM's room id, or a Discord server's id.
    pub place: String,
    /// Explicit human-readable scope badge (e.g. "Server: Co-op" or "DM: Alice").
    pub place_label: String,
    pub query: String,
    /// Exact user IDs bound by picking participant suggestions in this search.
    pub bindings: Vec<chat::SearchUserBinding>,
    /// Monotonic generation identifying one distinct search submission.
    pub generation: u64,
    /// Monotonic request id for the active HTTP page request (guards against
    /// stale responses when switching pages rapidly).
    pub active_request: u64,
    /// How many messages it found in all.
    pub total: u32,
    /// Currently displayed page of hits (`results.len() <= SEARCH_PAGE`).
    pub results: Vec<chat::SearchHit>,
    /// 1-based currently displayed page (`1..=total_pages()`).
    pub page: u32,
    /// 1-based page requested for the active HTTP fetch.
    pub requested_page: u32,
    /// Bumps whenever displayed page content switches, so the UI resets scroll.
    pub page_revision: i32,
    pub jump_revision: i32,
    pub jump_hint: SearchHint,
    /// A page of results is on its way.
    pub loading: bool,
    pub error: Option<String>,
    /// Items whose viewport preview fetch has already been queued on this page.
    pub preview_requested: HashSet<String>,
    /// Bounded LRU cache `(page, hits)` for this query (most recently used at back).
    pub page_cache: std::collections::VecDeque<(u32, Vec<chat::SearchHit>)>,
    /// Optional 0-based row index on the current page targeted by `#N` result jump.
    pub highlight_index: Option<usize>,
    /// Pending `#N` result highlight `(request_id, target_page, row_index)` applied
    /// only once the matching page arrives cleanly (never clobbered on fetch error).
    pub pending_highlight: Option<(u64, u32, usize)>,
}

/// Resolution state for an inline `discord.gg/...` invite card in chat messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InviteCardState {
    Loading,
    Ready(Box<chat::InvitePreview>),
    Invalid,
}

impl Search {
    /// Total navigable pages (clamped to Discord's `offset <= 9975` limit).
    pub fn total_pages(&self) -> u32 {
        if self.total == 0 {
            if self.results.is_empty() { 0 } else { 1 }
        } else {
            self.total.div_ceil(SEARCH_PAGE).min(SEARCH_MAX_PAGES)
        }
    }

    /// Raw total pages before Discord's offset cap (used for clear user hints).
    pub fn raw_total_pages(&self) -> u32 {
        self.total.div_ceil(SEARCH_PAGE)
    }

    /// Expected Discord API `offset` for the currently requested page.
    pub fn expected_offset(&self) -> u32 {
        self.requested_page
            .saturating_sub(1)
            .saturating_mul(SEARCH_PAGE)
    }

    pub fn has_prev(&self) -> bool {
        self.page > 1
    }

    pub fn has_next(&self) -> bool {
        let total = self.total_pages();
        total > 0 && self.page < total
    }

    /// Another page exists after the current one.
    pub fn more(&self) -> bool {
        self.has_next()
    }

    /// Compact Discord-style pagination window (`None` = ellipsis, `Some(p)` = page).
    /// Always at most 7 items so it fits inside the 420px search panel.
    pub fn page_window(&self) -> Vec<Option<u32>> {
        let total = self.total_pages();
        if total <= 1 {
            return Vec::new();
        }
        let current = self.page.clamp(1, total);
        if total <= 7 {
            return (1..=total).map(Some).collect();
        }
        let mut out = Vec::with_capacity(7);
        out.push(Some(1));
        if current <= 3 {
            for p in 2..=4 {
                out.push(Some(p));
            }
            out.push(None);
        } else if current >= total - 2 {
            out.push(None);
            for p in (total - 3)..total {
                out.push(Some(p));
            }
        } else {
            out.push(None);
            out.push(Some(current - 1));
            out.push(Some(current));
            out.push(Some(current + 1));
            out.push(None);
        }
        out.push(Some(total));
        out
    }
}

/// Adding friends to a DM, while the picker is open: to a one-to-one DM
/// it makes a new group, with the other person too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddPeople {
    pub room: String,
    pub query: String,
    /// The friends chosen, by user id, in the order chosen.
    pub chosen: Vec<String>,
    pub adding: bool,
    pub error: Option<String>,
}

/// The most people in a Discord group DM, this account included.
pub const GROUP_LIMIT: usize = 10;

/// The most conversations a message is forwarded to at once, as Discord's
/// client allows.
pub const FORWARD_LIMIT: usize = 5;

/// A message being forwarded, while its dialog is open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Forwarding {
    /// The room the message is in, and its item there.
    pub room: String,
    pub item: String,
    /// What the dialog shows of it: its text, or its first file's name.
    pub quote: String,
    /// The conversations chosen, in the order chosen, up to
    /// [`FORWARD_LIMIT`].
    pub chosen: Vec<String>,
    /// The message added to it when it was last sent, which the dialog
    /// shows again after a failure.
    pub note: String,
    /// Why it couldn't be forwarded to those chosen, after a try that
    /// failed there.
    pub error: Option<String>,
    /// What the dialog's search looks for.
    pub query: String,
    /// Those chosen when the search last changed, which list first while
    /// it's empty; see [`AppState::forward_places`].
    pub pinned: Vec<String>,
}

/// The conversations this account used, which rank where a message is
/// forwarded and where the quick switcher goes; see
/// [`AppState::forward_places`] and [`AppState::switcher_places`].
#[derive(Default)]
pub struct PlacesUsed {
    /// By Discord server or channel id, as Discord's clients counted them,
    /// with this session's uses added.
    uses: HashMap<String, chat::PlaceUses>,
    /// This session's uses, by channel id, added again to each count that
    /// comes.
    pending: Vec<(String, u64)>,
    /// The conversations opened this session, of every network, the latest
    /// first, up to sixteen.
    visited: Vec<String>,
    /// Discord's counts came, or were asked for.
    fresh: bool,
    asked: bool,
    /// Counts changes to the counts and to those opened lately.
    changes: u64,
}

/// A forward sent, until each conversation it went to answers.
struct ForwardSent {
    forwarding: Forwarding,
    waiting: Vec<String>,
    /// Where it wasn't forwarded, and why.
    failed: Vec<(String, String)>,
    /// Where the message added to it wasn't sent, and why.
    notes_unsent: Vec<(String, String)>,
}

/// A standalone picture shown in [`Viewer`] (not tied to a chat message
/// attachment, e.g. a full-resolution profile avatar).
#[derive(Clone, Debug, PartialEq)]
pub struct StandaloneViewer {
    pub url: String,
    pub name: String,
    pub preview: Option<Arc<Picture>>,
}

/// An image attachment shown large, and the message's other images to step to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Viewer {
    pub room: String,
    pub item: String,
    /// The attachment shown, by its place in the message.
    pub index: usize,
    /// Images at viewing size by attachment: `None` while one downloads,
    /// else the image or why it can't show.
    pub pictures: HashMap<usize, Option<Result<Arc<Picture>, &'static str>>>,
    /// Present when viewing a standalone image (such as a profile avatar)
    /// instead of a chat message attachment.
    pub standalone: Option<StandaloneViewer>,
}

/// A person's profile card: beside the member list, or large over the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileView {
    pub profile: Profile,
    pub large: bool,
    /// The role colour of this server's member, when this profile was opened
    /// from a server.
    pub role_color: Option<u32>,
    /// This profile was opened in a server, so its role colour may show.
    pub server_context: bool,
    /// The rest of a Discord profile is on its way.
    pub loading: bool,
    /// It shows the profile Yapfast kept from before while Discord's comes.
    pub kept: bool,
    /// Why Discord didn't give the rest.
    pub note: Option<String>,
    /// The full profile's Board, Activity or Wishlist tab has been opened,
    /// so a profile that comes later is asked after in turn.
    pub board_open: bool,
    pub activity_open: bool,
    pub wishlist_open: bool,
}

/// A tab on the full profile that asks Discord for more when it first opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileTab {
    Board,
    Activity,
    Wishlist,
}

/// A screen the top of the DM list opens in place of a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmScreen {
    /// The Discord friends list.
    Friends,
    /// Friend requests, message requests and spam.
    Requests,
}

/// A role someone clicked in a message: its name and the members known to have it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleView {
    pub id: String,
    pub name: String,
    pub color: Option<u32>,
    /// `None` while they're on their way.
    pub members: Option<Vec<ChatMember>>,
}

/// What the composer's next send does in a room, besides sending a new message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Compose {
    Reply {
        item: String,
        author: String,
        body: String,
        attachment: chat::ReplyAttachment,
        /// Whether the reply notifies the person it replies to.
        ping: bool,
    },
    /// Editing replaces the draft; cancelling or finishing restores it.
    Edit { item: String, draft: String },
}

#[derive(Default)]
pub struct AppState {
    /// Bots' controls and forms used, waiting for Discord's word.
    pub interactions: Interactions,
    /// The open room's apps' commands, once the person typed `/`.
    pub app_commands: AppCommands,
    /// A bot's form, open.
    pub interaction_modal: Option<InteractionModal>,
    /// The `/` picker and the app command being written in the composer.
    slash: slash::Slash,
    /// The message whose control last failed, and what its components say.
    pub interaction_failed: Option<(String, String)>,
    /// The choices of a bot's select menu, in a message or a form, open.
    pub select_menu: Option<SelectMenu>,
    pub voice: voice::State,
    /// Discord is linked on this device and connected.
    pub discord_online: bool,
    /// The linked Discord account's user id.
    pub discord_user: Option<String>,
    /// Its status as its settings keep it: `online`, `idle`, `dnd` or
    /// `invisible`.
    pub discord_presence: Option<String>,
    /// Its friends, by user id, and friend requests waiting for an answer.
    pub discord_friends: Arc<[String]>,
    /// Those it blocked, by name, and those it ignores, by user id.
    pub discord_blocked: Vec<chat::Blocked>,
    pub discord_ignored: Arc<[String]>,
    /// Who is who, as the Discord service knows them.
    #[cfg(feature = "discord")]
    pub discord_names: Option<yapfast_discord::service::SharedNames>,
    /// DMs pinned to the top of the DM list on this device, by room id, the
    /// first pinned first.
    pub pinned: Vec<String>,
    pub person_dialog: Option<PersonDialog>,
    /// The invite dialog of a Discord server or channel, while it's open.
    pub invite: Option<InviteDialog>,
    /// Join a Server, while it's open.
    pub join: Option<JoinDialog>,
    /// Membership verification (rules screening / application) dialog.
    pub verification: Option<VerificationDialog>,
    /// The application a clicked authorization link opened, while its
    /// dialog is open.
    pub oauth: Option<OAuthDialog>,
    /// The scheduled event a clicked event link opened, while its
    /// dialog is open.
    pub scheduled_event: Option<EventDialog>,
    /// The gift a clicked gift link opened, while its dialog is open.
    pub gift: Option<GiftDialog>,
    /// The codes of the gifts being redeemed, until Discord answers, so a
    /// dialog closed and opened again meanwhile shows the answer.
    pub redeeming_gifts: Vec<String>,
    /// The dialog that makes, changes or deletes a Discord channel or
    /// category, while it's open.
    pub channel_dialog: Option<ChannelDialog>,
    /// Asks before leaving a Discord server or group DM, while it's open.
    pub leave: Option<LeaveDialog>,
    /// Asks whether a channel dragged into a category takes its
    /// permissions, while it's open.
    pub move_sync: Option<MoveSync>,
    /// The editor of this account's Discord profile, its main one or one
    /// server's, while it's open; its pictures go when it closes.
    pub profile_editor: Option<ProfileEditor>,
    /// A Discord server's settings, while they're open: the open page's,
    /// and only while it is.
    pub server_settings: Option<ServerSettings>,
    /// A Discord channel's or category's settings, while they're open.
    pub channel_settings: Option<ChannelSettingsScreen>,
    /// Requests Discord holds back for two-factor authentication, the
    /// first one's prompt showing.
    pub mfa: Vec<MfaPrompt>,
    /// The same friends by name, as the friends list shows them.
    pub friends: Vec<chat::Friend>,
    pub friend_requests: Vec<chat::FriendRequest>,
    /// The Discord account's custom status, while it lasts.
    pub custom_status: Option<chat::CustomStatus>,
    /// Whether the Discord account shares the game it plays, and the game
    /// it shows.
    pub discord_show_game: bool,
    pub discord_playing: Option<chat::Playing>,
    #[cfg(feature = "discord")]
    pub discord_presence_preview: yapfast_discord::gateway::PresencePreview,
    /// How loud the Discord account's soundboard plays, as Discord keeps
    /// it: from 0 to 100, on its slider's curve.
    pub soundboard_volume: f32,
    /// The Discord account's join sounds: each one's server, none for
    /// every server without its own, then its sound's id and its sound's
    /// own server.
    pub join_sounds: Vec<JoinSound>,
    /// Every sound a join sound may be, once Settings asked for them.
    pub sound_catalog: Option<Arc<[voice::SoundGroup]>>,
    /// A Discord account is linked on this device, whether or not it's
    /// connected, and linking one, while that's under way.
    pub discord_linked: bool,
    pub discord_link: Option<DiscordLink>,
    /// Saved Discord accounts on this device (non-secret metadata only).
    #[cfg(feature = "discord")]
    pub discord_accounts: Vec<yapfast_discord::token::SavedAccount>,
    /// Modal dialog listing saved accounts to switch, add, or log out.
    pub manage_accounts_open: bool,
    /// True while the Manage Accounts modal is displaying the QR/token link flow.
    pub manage_accounts_adding: bool,
    /// Inline error shown in Manage Accounts when switching or removing fails.
    pub manage_accounts_error: Option<String>,
    /// True while switching accounts in the backend.
    pub switching_account: bool,
    pub add_friend: Option<AddFriend>,
    /// A screen of the DM list open in place of a conversation.
    pub dm_screen: Option<DmScreen>,
    /// Browse Channels, open in place of a server's conversation.
    pub browse: Option<BrowseChannels>,
    /// Whether a one-to-one DM shows its other person's profile beside it.
    pub profile_panel: bool,
    /// That profile, for the open DM.
    pub panel_profile: Option<ProfileView>,
    pub status_editor: Option<StatusEditor>,
    /// Whether Discord channels hidden from this account are listed, locked.
    pub show_hidden_channels: bool,
    /// Reading a Discord channel in Yapfast marks it read on Discord too.
    pub sync_discord_reads: bool,
    /// Whether a new reply notifies the person it replies to, until it's
    /// switched for that reply.
    pub reply_ping: bool,
    /// Tracking parameters come out of the links in sent messages.
    pub strip_tracking: bool,
    /// Nameplates aren't fetched or shown, in member lists or on the
    /// account's card.
    pub hide_nameplates: bool,
    /// Messages from people this account blocked don't show at all, rather
    /// than collapsed.
    pub hide_blocked: bool,
    pub show_blocked: bool,
    /// Whether message logger is enabled.
    pub message_logger: bool,
    /// A call from someone's menu starts without asking first.
    pub skip_call_prompt: bool,
    /// The member list's Activity panel's feed, in Discord's order: what
    /// everyone this account knows is doing, not just one server.
    pub activity_feed: Arc<[crate::chat::FeedEntry]>,
    /// Who of that feed a room's panel may show, as last answered for it.
    pub activity_people: Option<(String, Arc<[crate::chat::FeedPerson]>)>,
    /// The panel shows its header alone.
    pub activity_cards_hidden: bool,
    /// Which of the cosmetics people wear show, and are fetched.
    pub cosmetics: Cosmetics,
    pub switch_voice: Option<String>,
    /// A stream to watch once its call connects and they show sharing in
    /// it, as clicking them in the channel list asks: the voice channel and
    /// their user id. Discord drops a watch made before.
    pub pending_watch: Option<(String, String)>,
    /// A video call's room: the camera goes on once its call connects.
    pub pending_camera: Option<String>,
    /// Temporary member choices for ongoing DM calls only, never saved in layout.
    /// A declined invitation stays out of scope while others remain in that call.
    call_members: HashMap<String, Option<bool>>,
    /// The conversations visited before this one, newest last, and those
    /// stepped back from, for the title bar's back and forward arrows.
    pub nav_back: Vec<String>,
    pub nav_forward: Vec<String>,
    /// A step through that history is under way: it records no visit.
    pub nav_walking: bool,
    pub account: Option<String>,
    /// The account's name, avatar address and connection status, where the
    /// network gives them; a Discord-only build shows Discord's.
    pub account_name: Option<String>,
    /// The account's Discord username, shown in place of its status while
    /// the pointer is on the account card.
    pub account_username: Option<String>,
    #[cfg(feature = "discord")]
    pub account_settings: account_settings::AccountSettings,
    pub account_avatar: Option<String>,
    /// The decoration around the account's avatar and its nameplate, which
    /// the account card at the bottom of the sidebar shows; Discord's.
    pub account_decoration: Option<Arc<str>>,
    /// The profile effects fetched lately, oldest first, which the profiles
    /// shown name.
    pub profile_effects: Vec<Arc<crate::chat::ProfileEffect>>,
    pub account_nameplate: Option<crate::chat::Nameplate>,
    /// The account's own Discord profile, for its card's banner, theme, name
    /// and badges, once its card asked for it.
    pub account_profile: Option<Arc<Profile>>,
    /// Cached Discord profile primary theme / accent colours by user id, used
    /// for voice stage tile backgrounds.
    pub profile_tile_colors: HashMap<String, u32>,
    /// Custom voice-channel status lines by room id (`discord:<guild>:<channel>`).
    pub voice_statuses: HashMap<String, String>,
    /// Live voice-channel occupancy start times (Unix ms) by room id.
    pub voice_start_times: HashMap<String, u64>,
    /// Active DM/group call message ids by room id (`discord:@me:<channel>`).
    pub call_message_ids: HashMap<String, String>,
    /// Incoming calls locally silenced (hidden without declining) by room id and call message id.
    pub silenced_calls: HashMap<String, Option<String>>,
    /// Lazily resolved inline server invite cards in chat messages, by invite code.
    pub invite_cards: HashMap<String, InviteCardState>,
    pub account_status: Option<String>,
    pub preview: bool,
    pub busy: bool,
    pub trusted: bool,
    pub online: bool,
    pub storage: Option<&'static str>,
    pub notice: Option<String>,
    /// Per-room composer refusal message (e.g. AutoMod, 40004 restriction, slowmode).
    pub composer_error: Option<(String, String)>,
    /// Active account-level safety notice or messaging restriction from Discord.
    pub account_restriction: Option<chat::AccountRestriction>,
    /// User dismissed the current `account_restriction` banner for this session.
    pub account_restriction_dismissed: bool,
    /// Shared with the networks' lists they're shown from.
    pub rooms: Vec<Arc<ChatRoom>>,
    pub servers: Vec<Arc<ChatServer>>,
    /// What the card of a server's emoji shows of it beyond its name and icon,
    /// by server id, once Discord answered for it: how many of its members are
    /// online, and whether Discover lists it.
    pub server_previews: HashMap<String, chat::ServerPreview>,
    /// Who else is typing, by room.
    pub typing: HashMap<String, Vec<String>>,
    /// Role colours for typing users in server rooms, by room and display name.
    pub typing_colors: HashMap<String, HashMap<String, u32>>,
    /// The `@` or `#` word being typed in the composer, if any: its sigil and
    /// what follows it.
    pub mention_query: Option<(char, String)>,
    /// What the selected room's messages may mention besides people: Discord's
    /// roles, @everyone and @here, and its server's channels.
    pub mention_groups: Vec<MentionGroup>,
    /// Members of the selected room a search found for mentioning, beyond those
    /// listed.
    pub found_members: Vec<ChatMember>,
    /// Server icons and avatars that arrived, by address; those off screen
    /// go once many have.
    pub pictures: HashMap<String, Arc<Picture>>,
    /// Counts pictures arriving and going, so a client can tell when its own
    /// copies of them are out of date.
    pub picture_changes: u64,
    /// Counts changes to Discord servers' categories, and to the roles that
    /// decide who sees them, so a client can tell when
    /// [`Application::categories`] may list others.
    pub category_changes: u64,
    /// Counts changes to [`Self::rooms`] and [`Self::servers`], so a client
    /// can tell when its own copies of them are out of date. Whatever
    /// changes either counts it.
    pub list_changes: u64,
    pub navigation: Navigation,
    pub selected: Option<String>,
    /// The selected voice channel shows its chat in place of its call.
    pub voice_chat: bool,
    /// A Discord thread shown beside the selected channel.
    pub aside: Option<aside::Aside>,
    pub room_ready: bool,
    pub messages: Arc<Vec<Arc<ChatMessage>>>,
    /// The selected room's joined members, by role and then name; `None` while loading.
    pub members: Option<Result<Vec<ChatMember>, &'static str>>,
    /// Incremented whenever [`Self::members`] changes so the UI skips rebuilding
    /// unchanged 500+ member rosters on unrelated refreshes.
    pub members_version: u64,
    /// Allowed role names for the currently selected locked/hidden channel (`No Access` view).
    pub locked_roles: Vec<String>,
    /// Active Alt-hover read-only preview of a channel in the sidebar.
    pub peek: Option<PeekPreview>,
    /// Active hover preview of a live Go Live stream in the voice channel list.
    pub stream_preview: Option<StreamPreview>,
    /// A page of earlier history is on its way.
    pub loading_history: bool,
    /// The selected room's first message is loaded, so there's no earlier
    /// history to load.
    pub history_start: bool,
    /// Loading earlier history failed. It loads again only when asked
    /// with [`Action::Earlier`], rather than as the timeline scrolls.
    pub history_failed: bool,
    /// The timeline is a window of older messages, such as those around one
    /// jumped to, that doesn't reach the newest: live messages don't go in
    /// it, and the room counts them as unread. Newer pages load as it
    /// scrolls to its end, and [`Action::JumpToPresent`] leaves it.
    pub detached: bool,
    /// A page of newer messages, after the window, is on its way.
    pub loading_later: bool,
    /// Loading newer messages failed. They load again only when asked with
    /// [`Action::Later`], rather than as the timeline scrolls.
    pub later_failed: bool,
    /// The message the timeline should bring into view and highlight, and a
    /// count that changes with each jump, even to the same message.
    pub jump: Option<(String, u64)>,
    /// The selected room's first unread message as it was on opening the
    /// room, which the timeline draws the "New" divider above. It stays put
    /// while the room is open, as newer messages are read as they come.
    pub first_unread: Option<String>,
    /// The selected room's message that its new ones follow, as
    /// [`chat::first_new`] takes it: the last read on opening the room, or
    /// once its timeline came without that one, the newest it had. A reply
    /// to this account's message is highlighted only while it's new.
    pub seen: Option<String>,
    /// Changes each time the timeline should bring [`Self::first_unread`]
    /// to its top: once when it's found, and on [`Action::JumpToUnread`].
    pub unread_jump: u64,
    /// The newest message of the selected room is in view, with the window
    /// in front, as [`Action::Reading`] says; a Discord channel is read only
    /// then, as Discord's client reads it.
    pub reading: bool,
    /// The newest message was read since the "New" divider was placed, so
    /// the bar that jumps back to it is gone.
    pub caught_up: bool,
    pub sending: Option<String>,
    /// The selected room's message the user is asked to confirm deleting.
    pub confirm_delete: Option<String>,
    /// The message whose poll the user is asked to confirm closing now.
    pub confirm_end_poll: Option<String>,
    /// The poll being made, while its dialog is open.
    pub poll_draft: Option<PollDraft>,
    /// A message being forwarded, while its dialog is open.
    pub forwarding: Option<Forwarding>,
    /// An active Discord message report dialog, while it's open.
    pub report: Option<ReportDialog>,
    pub places_used: PlacesUsed,
    /// The Discord account's favourite emoji and the emoji it uses, which the
    /// emoji picker shows first.
    pub discord_emojis: DiscordEmojiLists,
    /// What the quick switcher searches for, while it's open.
    pub switcher: Option<String>,
    pub new_dm: Option<NewDm>,
    /// The selected DM's pinned messages, a search of it, and adding friends
    /// to it, each while it's open.
    pub pins: Option<Pins>,
    pub search: Option<Search>,
    pub edit_history: Option<chat::EditHistoryData>,
    /// Per-message inline translation state keyed by message item ID.
    pub translations: HashMap<String, crate::translate::MessageTranslation>,
    /// Monotonic counter bumped whenever `translations` changes.
    pub translations_version: u64,
    /// Built-in Message Translator plugin toggle (off by default).
    pub translator_plugin: bool,
    /// Built-in Chat Export plugin toggle (off by default).
    pub chat_export_plugin: bool,
    /// Explicit opt-in to include Message Logger deleted/edit data in Chat Export (off by default).
    pub export_include_logger: bool,
    /// Rooms with optional automatic message translation enabled.
    pub auto_translate_rooms: HashSet<String>,
    /// Configured translation target language (`"auto"`, `"en"`, `"ru"`, ...).
    pub translate_target_lang: String,
    /// The open Discord channel's list of its threads.
    pub threads: Option<ThreadList>,
    /// The Discord forum on screen.
    pub forum: Option<ForumView>,
    /// The "New Thread" form beside the open Discord channel.
    pub new_thread: Option<NewThread>,
    /// The form for a post in a Discord forum, kept while other rooms show.
    pub new_post: Option<NewPost>,
    /// The reaction the pointer stayed over, by item and key, who the
    /// latest reactions hovered were, and the Reactions window.
    pub hovered_reaction: Option<(String, String)>,
    pub reaction_tips: Vec<ReactionTip>,
    pub reactions: Option<ReactionsWindow>,
    /// The GIF picker, and the account's favourite GIFs once fetched,
    /// counting each change for the stars on messages' GIFs.
    pub gifs: GifPicker,
    pub favorite_gifs: Option<Vec<chat::FavoriteGif>>,
    pub favorite_gifs_changed: u32,
    /// The sticker picker, and Discord's default packs once they came.
    pub stickers: StickerPicker,
    pub add_people: Option<AddPeople>,
    /// The selected Discord channel's topic, once the backend has said it.
    pub topic: Option<Arc<chat::Topic>>,
    /// The image viewer, open over the selected room.
    pub viewer: Option<Viewer>,
    /// The video playing in the selected room.
    pub video: Option<chat::Video>,
    /// The profile card that's open.
    pub profile: Option<ProfileView>,
    pub role: Option<RoleView>,
    /// Changes when selecting a room, including selecting the same room to retry opening it.
    pub selection_version: u64,
    /// Changes after logout so adapters can clear their inputs and focus sign-in.
    pub reset_version: u64,
    drafts: HashMap<String, String>,
    compose: HashMap<String, Compose>,
    /// Files waiting in each room's composer for the next message.
    staged: HashMap<String, Vec<chat::Staged>>,
}

impl AppState {
    /// The Discord account's status is Do Not Disturb, `dnd`, which silences
    /// its notifications and ringing.
    pub fn do_not_disturb(&self) -> bool {
        self.discord_presence.as_deref() == Some("dnd")
    }

    pub fn selected_room(&self) -> Option<&ChatRoom> {
        self.rooms
            .iter()
            .map(Arc::as_ref)
            .find(|room| Some(&room.id) == self.selected.as_ref())
    }

    /// Whether Yapfast can show the place one of Discord's links names, as
    /// the action it maps to would; the browser opens the rest, such as a
    /// server the account isn't in, or any link while Discord is offline.
    #[cfg(feature = "discord")]
    pub fn opens_discord_route(&self, route: &discord::DiscordRoute) -> bool {
        use discord::DiscordRoute;
        let server = |guild: &str| {
            let id = discord::server_id(guild);
            self.servers.iter().any(|server| server.id == id)
        };
        match route {
            DiscordRoute::Invite { .. } => self.discord_online || self.preview,
            DiscordRoute::Authorize { .. } => self.discord_online || self.preview,
            // The event is looked up before it shows.
            DiscordRoute::Event { guild, .. } => {
                (self.discord_online || self.preview) && server(guild)
            }
            DiscordRoute::Gift { .. } => self.discord_online || self.preview,
            DiscordRoute::DirectMessages => self.discord_linked,
            DiscordRoute::Server { guild } => server(guild),
            DiscordRoute::Channel { guild, channel }
            | DiscordRoute::Message { guild, channel, .. } => {
                let room = discord::room_id(guild, channel);
                self.rooms.iter().any(|known| known.id == room)
                    // One not listed may be a thread, which opening asks for.
                    || (self.discord_online
                        && !self.preview
                        && guild != discord::DM_GUILD
                        && server(guild))
            }
            DiscordRoute::User { user } => {
                self.discord_online
                    || self.friends.iter().any(|friend| &friend.id == user)
                    || (self.selected_room().is_some() && self.person(user).is_some())
            }
        }
    }

    pub fn draft(&self) -> &str {
        self.selected
            .as_ref()
            .and_then(|id| self.drafts.get(id))
            .map_or("", String::as_str)
    }

    /// The draft of the room with this id, such as the thread beside's.
    pub fn draft_in(&self, room: &str) -> &str {
        self.drafts.get(room).map_or("", String::as_str)
    }

    /// The files waiting in the selected room's composer.
    pub fn staged(&self) -> &[chat::Staged] {
        self.selected
            .as_ref()
            .and_then(|id| self.staged.get(id))
            .map_or(&[], Vec::as_slice)
    }

    /// All file paths currently staged across every room's composer.
    pub fn all_staged_paths(&self) -> impl Iterator<Item = &std::path::Path> {
        self.staged
            .values()
            .flatten()
            .map(|staged| staged.path.as_path())
    }

    fn editing(&self) -> bool {
        matches!(self.compose(), Some(Compose::Edit { .. }))
    }

    pub fn compose(&self) -> Option<&Compose> {
        self.selected.as_ref().and_then(|id| self.compose.get(id))
    }

    /// A message the selected room or the thread beside it shows.
    pub fn message(&self, item: &str) -> Option<&ChatMessage> {
        self.messages
            .iter()
            .chain(self.aside.iter().flat_map(|aside| aside.messages.iter()))
            .find(|message| message.item == item)
            .map(Arc::as_ref)
    }

    /// Resolves `(room, message)` for an attachment action across the active room,
    /// beside-thread, open pins, or saved search results (including unopened channels).
    pub fn attachment_message(
        &self,
        room: Option<&str>,
        item: &str,
    ) -> Option<(String, &ChatMessage)> {
        if let Some(target) = room.filter(|r| !r.is_empty()) {
            if self.selected.as_deref() == Some(target)
                && let Some(msg) = self.messages.iter().find(|m| m.item == item)
            {
                return Some((target.to_owned(), msg.as_ref()));
            }
            if let Some(aside) = self.aside.as_ref().filter(|a| a.room == target)
                && let Some(msg) = aside.messages.iter().find(|m| m.item == item)
            {
                return Some((target.to_owned(), msg.as_ref()));
            }
            if let Some(Ok(pins)) = self
                .pins
                .as_ref()
                .filter(|p| p.room == target)
                .and_then(|p| p.messages.as_ref())
                && let Some(msg) = pins.iter().find(|m| m.item == item)
            {
                return Some((target.to_owned(), msg));
            }
            if let Some(hit) = self.search.as_ref().and_then(|s| {
                s.results
                    .iter()
                    .find(|h| h.room == target && h.message.item == item)
            }) {
                return Some((hit.room.clone(), &hit.message));
            }
            return None;
        }
        if let Some(msg) = self.messages.iter().find(|m| m.item == item) {
            return Some((self.selected.clone().unwrap_or_default(), msg.as_ref()));
        }
        if let Some(aside) = self.aside.as_ref()
            && let Some(msg) = aside.messages.iter().find(|m| m.item == item)
        {
            return Some((aside.room.clone(), msg.as_ref()));
        }
        if let Some(pins) = self.pins.as_ref()
            && let Some(Ok(list)) = pins.messages.as_ref()
            && let Some(msg) = list.iter().find(|m| m.item == item)
        {
            return Some((pins.room.clone(), msg));
        }
        if let Some(hit) = self
            .search
            .as_ref()
            .and_then(|s| s.results.iter().find(|h| h.message.item == item))
        {
            return Some((hit.room.clone(), &hit.message));
        }
        None
    }

    /// Whether this account's devices can write to the selected room.
    pub fn can_write(&self) -> bool {
        !self.busy
            && self.room_ready
            && self.shows_text()
            && self.selected_room().is_some_and(|room| self.writable(room))
    }

    /// Whether this device can write to a conversation: an encrypted Matrix
    /// room from a verified device, or a Discord channel that allows it while
    /// Discord is connected.
    pub fn writable(&self, room: &ChatRoom) -> bool {
        if !room.has_text() {
            false
        } else if room.network == Network::Discord {
            self.discord_online
                && !room.locked
                && !room.read_only
                && room
                    .timed_out_until
                    .is_none_or(|until| until <= crate::clock::now_ms())
        } else {
            self.preview || (self.trusted && room.encrypted)
        }
    }

    /// What reacting this device may do in a conversation: what a Discord
    /// channel allows while Discord is connected, which a read-only channel
    /// may; and in a Matrix room, all of it where it may write.
    pub fn reactable(&self, room: &ChatRoom) -> Reacts {
        if !room.has_text() {
            Reacts::None
        } else if room.network == Network::Discord {
            if self.discord_online && !room.locked {
                room.reacts
            } else {
                Reacts::None
            }
        } else if self.writable(room) {
            Reacts::Any
        } else {
            Reacts::None
        }
    }

    /// Text channels and group DMs list their members; voice channels and
    /// one-to-one DMs don't.
    pub fn lists_members(&self) -> bool {
        self.selected_room()
            .is_some_and(|room| !room.voice && !room.forum && !(room.direct && room.members <= 2))
    }

    /// The open one-to-one DM, whose other person has a profile.
    pub fn one_to_one(&self) -> Option<&ChatRoom> {
        self.selected_room()
            .filter(|room| room.direct && room.members <= 2 && room.person.is_some())
    }

    /// A dialog that takes the keyboard is open, over which the quick
    /// switcher doesn't open and a link handed from outside waits.
    pub fn dialog_open(&self) -> bool {
        self.interaction_modal.is_some()
            || self.select_menu.is_some()
            || !self.mfa.is_empty()
            || self.forwarding.is_some()
            || self.report.is_some()
            || self.new_dm.is_some()
            || self.add_friend.is_some()
            || self.status_editor.is_some()
            || self.person_dialog.is_some()
            || self.invite.is_some()
            || self.join.is_some()
            || self.oauth.is_some()
            || self.scheduled_event.is_some()
            || self.gift.is_some()
            || self.channel_dialog.is_some()
            || self.leave.is_some()
            || self.move_sync.is_some()
            || self.profile_editor.is_some()
            || self.server_settings.is_some()
            || self.channel_settings.is_some()
            || self.poll_draft.is_some()
            || self.confirm_delete.is_some()
            || self.confirm_end_poll.is_some()
            || self.reactions.is_some()
            || self.add_people.is_some()
            || self.switch_voice.is_some()
            || self.viewer.is_some()
    }

    /// The most conversations the back arrow remembers.
    const HISTORY: usize = 50;

    /// Notes that the conversation on screen gives way to `next`, which
    /// forgets what going back would have gone forward to.
    pub(crate) fn record_visit(&mut self, next: &str) {
        let Some(previous) = self
            .selected
            .as_deref()
            .filter(|previous| *previous != next)
        else {
            return;
        };
        if self.nav_back.last().map(String::as_str) != Some(previous) {
            let previous = previous.to_owned();
            self.nav_back.push(previous);
            if self.nav_back.len() > Self::HISTORY {
                self.nav_back.remove(0);
            }
        }
        self.nav_forward.clear();
    }

    /// Whether the title bar's back arrow has somewhere to go.
    pub fn can_go_back(&self) -> bool {
        self.nav_back
            .iter()
            .any(|id| self.rooms.iter().any(|room| &room.id == id))
    }

    /// Whether the title bar's forward arrow has somewhere to go.
    pub fn can_go_forward(&self) -> bool {
        self.nav_forward
            .iter()
            .any(|id| self.rooms.iter().any(|room| &room.id == id))
    }

    pub fn in_scope(&self, room: &ChatRoom) -> bool {
        match &self.navigation {
            Navigation::DirectMessages => room.direct,
            Navigation::Server(id) => {
                !room.direct
                    && self
                        .servers
                        .iter()
                        .any(|server| &server.id == id && server.channels.contains(&room.id))
            }
        }
    }

    /// Whether a muted channel stays out of the list, in a server set to
    /// hide them: the open one stays, and so does one that mentions this
    /// account, whose count the server shows on the rail.
    fn hidden_muted(&self, room: &ChatRoom) -> bool {
        room.muted && room.mentions == 0 && self.selected.as_ref() != Some(&room.id)
    }

    /// The rooms [`Self::in_scope`], in order, but for the muted channels a
    /// server hides, and the channels it leaves off a list of those this
    /// account follows, with their threads. It finds the server once, so it
    /// suits going through every room, as [`Self::in_scope`] for each
    /// doesn't with many servers.
    pub fn scoped_rooms(&self) -> impl Iterator<Item = &ChatRoom> {
        let server = match &self.navigation {
            Navigation::DirectMessages => None,
            Navigation::Server(id) => self.servers.iter().find(|server| &server.id == id),
        };
        let channels: Option<HashSet<&str>> = match &self.navigation {
            Navigation::DirectMessages => None,
            Navigation::Server(_) => Some(
                server
                    .map(|server| server.channels.iter().map(String::as_str).collect())
                    .unwrap_or_default(),
            ),
        };
        let hide_muted = server.is_some_and(|server| server.hide_muted);
        // A channel left off the list still shows while it, or a thread of
        // it, is open or mentions this account, as in Discord's client.
        let shown: HashSet<&str> = if channels.is_some() {
            self.rooms
                .iter()
                .filter(|room| {
                    room.unlisted && (room.mentions > 0 || self.selected.as_ref() == Some(&room.id))
                })
                .map(|room| room.parent.as_deref().unwrap_or(&room.id))
                .collect()
        } else {
            HashSet::new()
        };
        self.rooms
            .iter()
            .map(Arc::as_ref)
            .filter(move |room| match &channels {
                None => room.direct,
                Some(channels) => {
                    !room.direct
                        && channels.contains(room.id.as_str())
                        && !(hide_muted && self.hidden_muted(room))
                        && !(room.unlisted
                            && !shown.contains(room.parent.as_deref().unwrap_or(&room.id)))
                }
            })
    }

    /// Who else is typing in the open conversation, as the composer says it; empty
    /// when nobody is.
    pub fn typing_line(&self) -> String {
        let names = self
            .selected
            .as_ref()
            .and_then(|room| self.typing.get(room))
            .map(Vec::as_slice)
            .unwrap_or_default();
        if crate::clock::language() == crate::clock::Language::Russian {
            return match names {
                [] => String::new(),
                [one] => format!("{one} печатает..."),
                [one, two] => format!("{one} и {two} печатают..."),
                [one, two, three] => format!("{one}, {two} и {three} печатают..."),
                _ => "Несколько человек печатают...".into(),
            };
        }
        match names {
            [] => String::new(),
            [one] => format!("{one} is typing..."),
            [one, two] => format!("{one} and {two} are typing..."),
            [one, two, three] => format!("{one}, {two} and {three} are typing..."),
            _ => "Several people are typing...".into(),
        }
    }

    /// Who else is typing in the open conversation, paired with each person's
    /// known server role colour (when available).
    pub fn typing_people(&self) -> Vec<(&str, Option<u32>)> {
        let Some(room) = self.selected.as_deref() else {
            return Vec::new();
        };
        let Some(names) = self.typing.get(room) else {
            return Vec::new();
        };
        let room_colors = self.typing_colors.get(room);
        names
            .iter()
            .map(|name| {
                let color = room_colors
                    .and_then(|map| map.get(name).copied())
                    .or_else(|| {
                        self.members
                            .iter()
                            .flatten()
                            .flatten()
                            .chain(&self.found_members)
                            .find(|m| m.name == *name && m.color.is_some())
                            .and_then(|m| m.color)
                    })
                    .or_else(|| {
                        self.messages
                            .iter()
                            .rev()
                            .find(|m| m.author == *name && m.color.is_some())
                            .and_then(|m| m.color)
                    })
                    .or_else(|| {
                        self.voice
                            .participants
                            .iter()
                            .find(|p| p.user == *name && p.color.is_some())
                            .and_then(|p| p.color)
                    });
                (name.as_str(), color)
            })
            .collect()
    }

    /// Someone in the selected room, as far as Yapfast knows them: listed, found by a
    /// search, holding a role on show, writing lately, or only mentioned.
    pub fn person(&self, user: &str) -> Option<ChatMember> {
        let known = self
            .members
            .iter()
            .flatten()
            .flatten()
            .chain(&self.found_members)
            .chain(
                self.role
                    .iter()
                    .flat_map(|role| role.members.iter().flatten()),
            )
            .find(|member| member.id == user);
        if let Some(member) = known {
            return Some(member.clone());
        }
        let sender = |message: &&Arc<ChatMessage>| {
            message.sender == user || discord::sender_user(&message.sender) == Some(user)
        };
        if let Some(message) = self.messages.iter().rev().find(sender) {
            return Some(ChatMember {
                bot: false,
                id: user.to_owned(),
                name: message.author.clone(),
                username: None,
                role: Role::Member,
                avatar: message.avatar.clone(),
                decoration: None,
                nameplate: None,
                style: None,
                group: None,
                presence: None,
                color: message.color,
                color_gradient: message.color_gradient,
                activity: None,
                activities: Default::default(),
                roles: Default::default(),
                timed_out_until: None,
                tag: None,
                group_icon: None,
                role_icon: None,
                boosting_since: None,
            });
        }
        // Someone in a Discord voice channel, as it lists them, the open
        // one's first; their profile fills in the rest.
        if let Some((guild, person)) = self
            .selected_room()
            .into_iter()
            .chain(self.rooms.iter().map(Arc::as_ref))
            .find_map(|room| {
                room.people
                    .iter()
                    .find(|person| person.id == user)
                    .map(|person| (&room.id, person))
            })
        {
            let (presence, activity, activities) = self.cached_person_presence(user);
            return Some(ChatMember {
                bot: false,
                id: user.to_owned(),
                name: person.name.clone(),
                username: None,
                role: Role::Member,
                avatar: person.avatar.clone(),
                decoration: self.cached_person_decoration(guild, user),
                nameplate: None,
                style: None,
                group: None,
                presence,
                color: None,
                color_gradient: None,
                activity,
                activities,
                roles: Default::default(),
                timed_out_until: None,
                tag: None,
                group_icon: None,
                role_icon: None,
                boosting_since: None,
            });
        }
        if let Some(person) = self
            .voice
            .participants
            .iter()
            .find(|person| person.id == user)
        {
            let (presence, activity, activities) = self.cached_person_presence(user);
            let decoration = self
                .voice
                .room
                .as_deref()
                .and_then(|room| self.cached_person_decoration(room, user));
            return Some(ChatMember {
                bot: false,
                id: user.to_owned(),
                name: person.user.clone(),
                username: None,
                role: Role::Member,
                avatar: person.avatar.clone(),
                decoration,
                nameplate: None,
                style: None,
                group: None,
                presence,
                color: person.color,
                color_gradient: None,
                activity,
                activities,
                roles: Default::default(),
                timed_out_until: None,
                tag: None,
                group_icon: None,
                role_icon: None,
                boosting_since: None,
            });
        }
        let target = Target::User(user.to_owned());
        let mentioned = self
            .messages
            .iter()
            .flat_map(|message| &message.mentions)
            .find(|mention| mention.target == target)
            .map(|mention| mention.text.trim_start_matches('@').to_owned());
        // Matrix links name no one; their id does.
        let name = mentioned.or_else(|| user.starts_with('@').then(|| user.to_owned()))?;
        Some(ChatMember {
            bot: false,
            id: user.to_owned(),
            name,
            username: None,
            role: Role::Member,
            avatar: None,
            decoration: None,
            nameplate: None,
            style: None,
            group: None,
            presence: None,
            color: None,
            color_gradient: None,
            activity: None,
            activities: Default::default(),
            roles: Default::default(),
            timed_out_until: None,
            tag: None,
            group_icon: None,
            role_icon: None,
            boosting_since: None,
        })
    }

    fn cached_person_presence(
        &self,
        user: &str,
    ) -> (
        Option<crate::chat::Presence>,
        Option<String>,
        crate::chat::Activities,
    ) {
        if let Some(friend) = self.friends.iter().find(|friend| friend.id == user) {
            return (
                friend.presence,
                friend.activity.clone(),
                friend.activities.clone(),
            );
        }
        if let Some(dm) = self
            .rooms
            .iter()
            .find(|room| room.direct && room.person.as_deref() == Some(user))
            && (dm.presence.is_some() || dm.activity.is_some() || !dm.activities.is_empty())
        {
            return (dm.presence, dm.activity.clone(), dm.activities.clone());
        }
        (None, None, Default::default())
    }

    fn cached_person_decoration(&self, room: &str, user: &str) -> Option<Arc<str>> {
        if self.discord_user.as_deref() == Some(user) {
            return self.account_decoration.clone();
        }
        #[cfg(feature = "discord")]
        if let Some(names) = self.discord_names.as_ref() {
            let guild = discord::parse_room(room)
                .map(|(guild, _)| guild)
                .filter(|guild| *guild != yapfast_discord::ready::PRIVATE);
            return names.read().decoration(guild, user);
        }
        let _ = room;
        None
    }

    /// Who and what a message in the selected room may mention: its members, those
    /// found by name and those who wrote lately, then its roles and groups. This
    /// account isn't one of them.
    pub fn mention_candidates(&self) -> Vec<Candidate> {
        let Some(room) = self.selected.as_deref() else {
            return vec![];
        };
        let on_discord = Network::of(room) == Network::Discord;
        let mut seen: HashSet<String> = [&self.discord_user, &self.account]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let mut candidates = Vec::new();
        let listed = self.members.iter().flatten().flatten();
        let people = listed.chain(&self.found_members).map(|member| {
            (
                member.id.as_str(),
                &member.name,
                member.username.as_ref(),
                &member.avatar,
                member.color,
            )
        });
        let authors = self.messages.iter().map(|message| {
            (
                message.sender.as_str(),
                &message.author,
                None,
                &message.avatar,
                message.color,
            )
        });
        for (id, name, username, avatar, color) in people.chain(authors) {
            let id = discord::sender_user(id).unwrap_or(id);
            if id.is_empty() || name.is_empty() || !seen.insert(id.to_owned()) {
                continue;
            }
            candidates.push(Candidate {
                name: name.clone(),
                // Matrix names people by their user id.
                username: if on_discord {
                    username.cloned()
                } else {
                    Some(id.to_owned())
                },
                mention: if on_discord {
                    format!("<@{id}>")
                } else {
                    let name = name.replace(['[', ']'], "");
                    format!("[{name}](https://matrix.to/#/{id})")
                },
                avatar: avatar.clone(),
                color,
                group: false,
                channel: false,
                voice: false,
            });
        }
        candidates.extend(self.mention_groups.iter().map(|group| Candidate {
            name: group.name.clone(),
            username: None,
            mention: group.mention.clone(),
            avatar: None,
            color: group.color,
            group: true,
            channel: group.channel,
            voice: group.voice,
        }));
        candidates
    }

    /// What the word being typed may mean: for `@`, people, best first, then
    /// roles and groups; for `#`, channels.
    pub fn mention_suggestions(&self) -> Vec<Candidate> {
        let Some((sigil, query)) = &self.mention_query else {
            return vec![];
        };
        let (groups, people): (Vec<Candidate>, Vec<Candidate>) = self
            .mention_candidates()
            .into_iter()
            .filter(|candidate| candidate.sigil() == *sigil)
            .partition(|candidate| candidate.group);
        if *sigil == '#' {
            return mention::matching(&groups, query, MENTION_SUGGESTIONS)
                .into_iter()
                .cloned()
                .collect();
        }
        let people = mention::matching(&people, query, MENTION_SUGGESTIONS);
        let groups = mention::matching(&groups, query, MENTION_GROUPS);
        people.into_iter().chain(groups).cloned().collect()
    }

    /// Text, or files to go with it; an edit changes only the text.
    pub fn can_send(&self) -> bool {
        self.can_write()
            && self.sending.is_none()
            && (!self.draft().trim().is_empty() || (!self.editing() && !self.staged().is_empty()))
    }

    pub fn can_attach(&self) -> bool {
        self.can_write()
            && !self.preview
            && !self.editing()
            && self.staged().len() < chat::MAX_FILES
    }

    /// Why files dropped on the window can't go with the next message, if
    /// they can't.
    pub fn drop_refusal(&self, paths: &[PathBuf]) -> Option<chat::Refusal> {
        let limit = self.selected_room().map_or(0, |room| room.upload_limit);
        chat::Refusal::of(paths, self.staged().len(), limit)
    }

    /// Where files dropped on the window go, as Discord's client names it:
    /// `#general`, `@Sam` for a DM, `"Plans"` for a thread, and a group DM
    /// or voice channel by its name alone.
    pub fn upload_destination(&self) -> String {
        self.selected_room()
            .map(|room| self.destination(room))
            .unwrap_or_default()
    }

    /// A conversation's name as Discord's client names it where a message
    /// goes: `#general`, `@Sam` for a DM, `"Plans"` for a thread, and a
    /// group DM or voice channel by its name alone.
    pub fn destination(&self, room: &ChatRoom) -> String {
        if room.parent.is_some() {
            format!("\"{}\"", room.name)
        } else if room.direct && room.members <= 2 && room.person.is_some() {
            format!("@{}", room.name)
        } else if room.direct || room.voice {
            room.name.clone()
        } else {
            format!("#{}", room.name)
        }
    }

    /// Whether the next message's files can be marked as spoilers.
    pub fn can_mark_spoilers(&self) -> bool {
        self.selected_room()
            .is_some_and(|room| room.capabilities.spoilers)
    }

    /// Whether a message of room `from` can be forwarded into this
    /// conversation from this device: one of the same network that it may
    /// write in, other than a forum, whose posts start with their own title.
    pub fn can_forward_to(&self, from: &str, room: &ChatRoom) -> bool {
        !self.busy
            && room.network == Network::of(from)
            && room.capabilities.forward
            && !room.forum
            && self.writable(room)
    }

    /// How this Discord account stands with a Discord user.
    pub fn relation(&self, user: &str) -> Relation {
        if self.discord_user.as_deref() == Some(user) {
            Relation::Me
        } else if self.discord_friends.iter().any(|friend| friend == user) {
            Relation::Friend
        } else {
            match self
                .friend_requests
                .iter()
                .find(|request| request.id == user)
            {
                Some(request) if request.incoming => Relation::Incoming,
                Some(_) => Relation::Outgoing,
                None if self.is_discord_bot(user) => Relation::Bot,
                None => Relation::Stranger,
            }
        }
    }

    /// Whether a Discord user is a bot or an app, as far as it's known.
    fn is_discord_bot(&self, user: &str) -> bool {
        #[cfg(feature = "discord")]
        return self
            .discord_names
            .as_ref()
            .is_some_and(|names| names.read().is_bot(user));
        #[cfg(not(feature = "discord"))]
        {
            let _ = user;
            false
        }
    }

    /// Whether this Discord account blocked a Discord user.
    pub fn is_blocked(&self, user: &str) -> bool {
        self.discord_blocked
            .iter()
            .any(|blocked| blocked.id == user)
    }

    /// The selected conversation, when it's a DM or group DM whose network
    /// lets it do what `can` asks, and not a message request.
    pub fn dm_that(
        &self,
        can: impl Fn(&crate::network::Capabilities) -> bool,
    ) -> Option<&ChatRoom> {
        self.selected_room()
            .filter(|room| room.direct && !room.request && can(&room.capabilities))
    }

    /// Where a search from the selected conversation looks: a DM itself,
    /// and a Discord server channel's whole server, as Discord's does.
    pub fn search_place(&self) -> Option<String> {
        let room = self.conversation_that(|can| can.search)?;
        Some(match discord::parse_room(&room.id) {
            Some((guild, _)) if !room.direct => discord::server_id(guild),
            _ => room.id.clone(),
        })
    }

    /// Explicit human-readable label for a search scope (`Server: ...`, `DM: ...`, etc.).
    pub fn search_place_label(&self, place: &str) -> String {
        if let Some(server) = self.servers.iter().find(|s| s.id == place) {
            return format!("{}: {}", crate::clock::tr("Server", "Сервер"), server.name);
        }
        if let Some(room) = self.rooms.iter().find(|r| r.id == place) {
            if room.direct {
                if room.participants.len() > 2 || (room.person.is_none() && room.members > 2) {
                    return format!(
                        "{}: {}",
                        crate::clock::tr("Group DM", "Групповые ЛС"),
                        room.name
                    );
                }
                return format!("{}: {}", crate::clock::tr("DM", "ЛС"), room.name);
            }
            return format!("#{}", room.name);
        }
        place.to_owned()
    }

    /// Whether a previously opened search scope is still accessible to this account.
    pub fn search_place_accessible(&self, place: &str) -> bool {
        self.servers.iter().any(|s| s.id == place)
            || self
                .rooms
                .iter()
                .any(|r| r.id == place && !r.request && !r.locked && r.capabilities.search)
    }

    /// The saved search while its scope remains accessible (persists across chat/server switches).
    pub fn search_shown(&self) -> Option<&Search> {
        self.search
            .as_ref()
            .filter(|search| self.search_place_accessible(&search.place))
    }

    /// Whether the active search belongs to the currently selected chat/server scope.
    pub fn search_in_current_place(&self) -> bool {
        let Some(current) = self.search_place() else {
            return false;
        };
        self.search_shown()
            .is_some_and(|search| search.place == current)
    }

    /// The selected conversation, when it shows messages this account may
    /// read, its network lets it do what `can` asks, and it isn't a message
    /// request.
    pub fn conversation_that(
        &self,
        can: impl Fn(&crate::network::Capabilities) -> bool,
    ) -> Option<&ChatRoom> {
        self.selected_room().filter(|room| {
            self.shows_text() && !room.locked && !room.request && can(&room.capabilities)
        })
    }

    /// Whether an incoming call in `room_id` was locally silenced without declining
    /// and has not been replaced by a newer call (`message_id`).
    pub fn is_call_silenced(&self, room_id: &str) -> bool {
        let Some(silenced_msg) = self.silenced_calls.get(room_id) else {
            return false;
        };
        match (
            silenced_msg.as_deref(),
            self.call_message_ids.get(room_id).map(String::as_str),
        ) {
            (Some(silenced), Some(current)) => silenced == current,
            _ => true,
        }
    }

    /// The selected room shows messages: it isn't a voice room, or it's a
    /// voice channel showing its chat.
    pub fn shows_text(&self) -> bool {
        self.selected_room()
            .is_some_and(|room| !room.voice || self.voice_chat)
    }

    /// Who is in the selected DM besides this account, as far as Yapfast knows:
    /// the other person, or a group's members once they're listed.
    fn dm_people(&self) -> HashSet<&str> {
        let room = self.selected_room();
        room.and_then(|room| room.person.as_deref())
            .into_iter()
            .chain(
                self.members
                    .iter()
                    .flatten()
                    .flatten()
                    .map(|member| member.id.as_str()),
            )
            .collect()
    }

    /// How many more people the friends picker may choose: a group holds
    /// [`GROUP_LIMIT`].
    pub fn group_room(&self) -> usize {
        let members = self.selected_room().map_or(0, |room| room.members.max(2));
        GROUP_LIMIT.saturating_sub(members as usize)
    }

    /// The friends the picker offers: those not in the DM already, whose
    /// names start with its query, or a word of them.
    pub fn addable_friends(&self) -> Vec<&chat::Friend> {
        let Some(picker) = &self.add_people else {
            return vec![];
        };
        let query = picker.query.trim().to_lowercase();
        let present = self.dm_people();
        self.friends
            .iter()
            .filter(|friend| !present.contains(friend.id.as_str()))
            .filter(|friend| {
                let name = friend.name.to_lowercase();
                name.starts_with(&query)
                    || name.split_whitespace().any(|word| word.starts_with(&query))
            })
            .collect()
    }

    pub fn can_join_voice(&self, id: &str) -> bool {
        !matches!(self.voice.phase, Phase::Joining | Phase::Leaving)
            && self.rooms.iter().any(|room| {
                room.id == id
                    // A Discord DM or group DM has a call; a request waits for an answer.
                    && (room.voice
                        || (room.direct && room.capabilities.dm_calls && !room.request))
                    && !room.locked
                    && !room.join_locked
                    && if room.network == Network::Discord {
                        self.discord_online && !self.busy
                    } else {
                        self.preview
                            || (self.trusted && self.online && room.encrypted && !self.busy)
                    }
            })
    }
}

/// How the linked Discord account stands with someone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relation {
    Me,
    Friend,
    /// They sent this account a friend request.
    Incoming,
    /// This account sent them one.
    Outgoing,
    /// A bot or an app, which Discord refuses friend requests to.
    Bot,
    Stranger,
}

/// Metadata captured when opening a Save dialog so closing the image viewer or
/// switching rooms before confirming the path still saves the intended file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveFallback {
    pub room: String,
    pub url: Option<String>,
    pub standalone: bool,
}

pub enum Action {
    #[cfg(feature = "discord")]
    AccountSettings(account_settings::AccountSettingsAction),
    UseButton {
        item: String,
        custom_id: String,
    },
    OpenSelect {
        item: String,
        custom_id: String,
    },
    OpenModalSelect(usize),
    ToggleSelect(usize),
    SearchSelect(String),
    SubmitSelect,
    /// Closes the open menu: a menu of several options sends what changed,
    /// as Discord's does when its dropdown closes.
    CloseSelect,
    /// The form's field at `index` takes `value`: a text input's text, the
    /// option a radio group picks, the option a checkbox group checks or
    /// unchecks; a checkbox is checked or unchecked whatever it is.
    SetModalField {
        index: usize,
        value: String,
    },
    /// Files for the form's file upload at `index`, after those it has.
    AddModalFiles {
        index: usize,
        files: Vec<PathBuf>,
    },
    /// The form's file upload at `index` leaves out its `file`th file.
    RemoveModalFile {
        index: usize,
        file: usize,
    },
    SubmitModal,
    CloseModal,
    /// The draft is `/` and what follows it, to find an app command by.
    /// See application/slash.rs.
    SlashQuery(String),
    /// One of the commands the picker offers, by its place.
    PickCommand(usize),
    /// What the person entered for an option of the command being written.
    SetCommandOption {
        index: usize,
        value: String,
    },
    /// Runs the command `command` (its id in the index), on `target`, the
    /// message item or user a context-menu command acts on, or as written
    /// in the composer with none.
    RunAppCommand {
        command: String,
        target: Option<String>,
    },
    /// A message's or a person's menu opened: asks for the open room's
    /// command index, unless it's kept, for the menu's "Apps".
    AskAppCommands,
    /// The composer writes this option of the command, as Tab or a click on
    /// its pill moves to it.
    FocusCommandOption(usize),
    /// Escape closes the list over the composer, then the command being
    /// written; with `true`, Backspace in an empty first option puts the
    /// command's name back to pick another.
    CloseCommand(bool),
    /// Hides an ephemeral message, the item, as Discord's "Dismiss message"
    /// does: only here, with no request. Phase 1d; application/ephemeral.rs.
    DismissEphemeral(String),
    Navigate(Navigation),
    SelectRoom(String),
    /// Mark a listed conversation read, or every conversation of a listed
    /// server, as their menus do.
    MarkRead(String),
    /// Mark all unread server messages across all Discord servers read.
    ReadAllNotifications,
    /// Go to wherever a conversation is listed and open it.
    Open(String),
    /// [`Action::Open`], showing the conversation's messages: a voice
    /// channel's chat rather than its call, as a notification from it does.
    OpenChat(String),
    /// Show the selected voice channel's chat, or with `false` its call.
    ShowVoiceChat(bool),
    /// Go to the call this account is in, from the voice panel's link to it:
    /// its server and channel, or its DM; nothing while it already shows.
    GoToCall,
    /// Show a Discord thread beside the open channel, as its link in a
    /// message does; anything else opens as [`Action::Open`] does.
    OpenAside(String),
    CloseAside,
    /// Show the thread beside the open channel in place of it.
    ExpandAside,
    /// Load the thread beside's earlier messages.
    AsideEarlier,
    SetAsideDraft(String),
    SendAside,
    /// Leave reply or edit mode in the thread beside.
    CancelAsideCompose,
    /// Add files to the thread beside's next message.
    StageAside(Vec<PathBuf>),
    /// Take the file at this index out of the thread beside's next message.
    UnstageAside(usize),
    /// Mark the file at this index of the thread beside's next message as a
    /// spoiler, or not.
    ToggleAsideSpoiler(usize),
    SetDraft(String),
    /// The `@` or `#` word being typed in the composer changed, or there's
    /// none now: its sigil and what follows it.
    MentionQuery(Option<(char, String)>),
    /// Open the dialog for starting a DM, look for people in it, start one, or close it.
    OpenNewDm,
    /// Edit this account's newest message that can be edited, as Up in an empty
    /// composer does.
    EditLast,
    NewDmQuery(String),
    StartDm(Contact),
    CloseNewDm,
    Send,
    Reply(String),
    Edit(String),
    CancelCompose,
    React {
        item: String,
        key: String,
    },
    RequestDelete(String),
    /// Delete a message without asking first, as Shift and a click on its
    /// Delete do in Discord's client.
    DeleteNow(String),
    /// Vote for these answers of a Discord message's poll, by item, in
    /// place of this account's vote; none takes it back.
    Vote {
        item: String,
        answers: Vec<u64>,
    },
    /// Open the "Create a Poll" dialog for the open Discord conversation.
    OpenPollDraft,
    EditPoll(PollEdit),
    PostPoll,
    ClosePollDraft,
    /// Ask to make sure before closing this account's poll, by item.
    AskEndPoll(String),
    CancelEndPoll,
    /// Close the poll asked about now.
    EndPoll,
    /// Open the Reactions window on who voted in a message's poll, by
    /// item: for one answer, or the first.
    ShowVoters {
        item: String,
        answer: Option<u64>,
    },
    /// Pin a message of the selected room to its pinned messages, or
    /// unpin it if it's there.
    PinMessage(String),
    /// Open the forward dialog for a message of the selected room.
    StartForward(String),
    /// Choose a conversation to forward that message to, or leave it out.
    ChooseForward(String),
    /// Search the conversations it may go to.
    SearchForward(String),
    /// Forward it to those chosen, with this message added.
    Forward(String),
    CloseForward,
    /// Open the Discord report dialog for a specific message of the selected room or side thread.
    OpenReportMessage {
        item: String,
        aside: bool,
    },
    /// Choose a category/reason node inside the active report dialog.
    ReportChooseChild(i64),
    /// Toggle a multi-select/checkbox option inside the active report dialog.
    ReportToggleOption {
        element: String,
        value: String,
    },
    /// Return to the previous step in the active report dialog.
    ReportBack,
    /// Retry loading Discord's report menu after a load error.
    ReportRetryMenu,
    /// Explicitly submit the report for the bound message target.
    SubmitReport,
    /// Close the active report dialog without submitting.
    CloseReport,
    /// Open the edit history sidebar for a message.
    ViewEditHistory(String),
    /// Close the edit history sidebar.
    CloseEditHistory,
    /// Clear all logged messages and edit history.
    ClearMessageLog,
    /// Hide a specific retained deleted message from view and logger.
    HideDeletedMessage(String),
    /// Hide all currently retained deleted messages from view and logger.
    HideAllDeletedMessages,
    /// Toggle message logger.
    SetMessageLogger(bool),
    /// Enable or disable the built-in Message Translator plugin.
    SetTranslatorPlugin(bool),
    /// Enable or disable the built-in Chat Export plugin.
    SetChatExportPlugin(bool),
    /// Explicitly opt in/out of including Message Logger deleted/edit history in Chat Export.
    SetExportIncludeLogger(bool),
    /// Translate a message inline (by item ID) into the configured target language.
    TranslateMessage(String),
    /// Hide a message's inline translation (retaining cached text).
    HideTranslation(String),
    /// Set the target language code for message translation (`"auto"`, `"en"`, `"ru"`, ...).
    SetTranslateTargetLang(String),
    /// Hydrate persisted auto-translate rooms from `layout.json`.
    SetAutoTranslateRooms(HashSet<String>),
    SetAutoTranslationConsent(bool),
    /// Toggle automatic message translation for a channel or DM.
    ToggleAutoTranslateRoom(String),
    /// Delivery of an asynchronous message translation request.
    TranslationReady {
        request_id: u64,
        room: String,
        item: String,
        target_lang: String,
        result: Result<(String, Option<String>), String>,
    },
    /// Export loaded chat history for a channel or DM to HTML or Markdown.
    ExportChat(String),
    /// Open the quick switcher, or close it if it's open.
    ToggleSwitcher,
    /// Search the places it goes to.
    SearchSwitcher(String),
    /// Go to a conversation or server it found, and close it.
    SwitchTo(String),
    CloseSwitcher,
    ConfirmDelete,
    CancelDelete,
    Retry(String),
    CancelSend(String),
    /// Add files to the selected room's next message.
    Stage(Vec<PathBuf>),
    /// Take the file at this index out of the next message.
    Unstage(usize),
    /// Mark the file at this index of the next message as a spoiler, or not.
    ToggleSpoiler(usize),
    /// Save the attachment at `index` of an item.
    SaveAttachment {
        item: String,
        index: usize,
        path: PathBuf,
        fallback: Option<SaveFallback>,
    },
    /// Copy the picture of the attachment at `index` of an item.
    CopyAttachment {
        item: String,
        index: usize,
    },
    /// Show an item's image attachment large.
    ViewImage {
        item: String,
        index: usize,
    },
    /// Show an image from a specific room (such as an unopened channel search hit).
    ViewImageInRoom {
        room: String,
        item: String,
        index: usize,
    },
    /// Show the currently open profile's avatar large in the image viewer.
    ViewProfileAvatar,
    /// Play an item's video attachment where it shows, at most `width` by
    /// `height` pixels.
    PlayVideo {
        item: String,
        index: usize,
        width: u32,
        height: u32,
    },
    /// Control the video playing.
    Video(chat::VideoCommand),
    /// Show the message's next image, or with -1 its previous one, wrapping around.
    StepImage(isize),
    CloseImage,
    DismissNotice,
    DismissComposerError,
    DismissAccountRestriction,
    /// Load the page of history before the selected room's oldest loaded
    /// message, as the timeline does when scrolled near its top, unless one
    /// is on its way or the first message is loaded.
    Earlier,
    /// Items in or near the selected timeline's viewport, in timeline order,
    /// and whether it follows the newest message.
    VisibleMessages {
        room: String,
        items: Vec<String>,
        at_end: bool,
    },
    /// Show the selected room's message with this item; see
    /// [`AppState::jump`]. When the timeline doesn't have it, the messages
    /// around it load in its place; see [`AppState::detached`].
    Jump(String),
    /// Open a room, unless it's open, and show its message with this item,
    /// as [`Action::Jump`] does.
    JumpInRoom {
        room: String,
        item: String,
    },
    /// Show the selected room's first unread message; see
    /// [`AppState::first_unread`].
    JumpToUnread,
    /// Whether the newest message of the selected room is in view, with the
    /// window in front and no jump settling; see [`AppState::reading`].
    Reading(bool),
    /// Load the page after the newest message of a window of older ones,
    /// as the timeline does when scrolled near its end, unless one is on
    /// its way.
    Later,
    /// Show the selected room's newest messages again in place of a window
    /// of older ones.
    JumpToPresent,
    /// Download pictures that show outside the state, such as the emoji
    /// picker's; see [`DiscordCommand::Pictures`].
    LoadPictures(Vec<String>),
    /// Download pictures the emoji picker shows or is about to, nearest
    /// first, ahead of those it asked for before: one already on its way moves
    /// up rather than going twice. Nothing on screen changes until they come.
    LoadPicturesFirst(Vec<String>),
    /// The emoji picker closed: lets go of the custom emoji pictures in memory
    /// but those the messages on screen show, since the disk cache holds them
    /// and the next look reads them again.
    UnloadEmojiPictures,
    /// The emoji picker scrolled on: lets go of the custom emoji pictures
    /// but these, which are near what it shows, and those shown elsewhere.
    KeepEmojiPictures(Vec<String>),
    /// The emoji picker opened: every custom emoji's picture not yet in the
    /// disk cache is fetched to it, once a session, after whatever shows.
    CacheEmojiPictures,
    Login {
        homeserver: String,
        username: String,
        password: String,
    },
    Restore,
    Recover(String),
    RefreshTrust,
    RetrySync,
    Logout,
    Preview,
    RequestJoinVoice(String),
    /// Join a room's call with the camera on, as Discord's video call button does.
    StartVideoCall(String),
    /// Go back to the conversation visited before this one, as Discord's
    /// title bar arrow and Alt+Left do.
    NavigateBack,
    /// Go forward again after going back.
    NavigateForward,
    /// Answer a Discord DM call ringing this account: join it, leaving any
    /// other call, without opening the conversation; or decline it.
    AcceptCall(String),
    DeclineCall(String),
    /// Silence and hide an incoming call locally without telling Discord we declined.
    SilenceCall(String),
    /// Send a Discord user a friend request, or accept theirs.
    Befriend(String),
    /// Show a screen of the DM list in place of the conversation.
    OpenDmScreen(DmScreen),
    /// Show Browse Channels for the Discord server navigated to in place
    /// of its conversation.
    BrowseChannels,
    /// Tick a channel's box in Browse Channels, by its room id, or a
    /// category's switch, or clear it with `follow` false.
    BrowseFollow {
        room: String,
        follow: bool,
    },
    /// Open the DM with someone, by Discord user id or Matrix ID, starting
    /// one with a Discord friend or a Matrix user if there's none.
    MessagePerson(String),
    /// Send someone a message from their profile card, in their DM, which
    /// opens, or starts as [`Action::MessagePerson`] starts one.
    MessageFromProfile {
        user: String,
        text: String,
    },
    /// Show or hide the other person's profile beside a one-to-one DM.
    ShowProfilePanel(bool),
    /// Ignore a Discord user's friend request, or cancel this account's.
    RemoveFriendRequest(String),
    /// Pin a DM to the top of the DM list, or unpin it.
    Pin {
        room: String,
        pinned: bool,
    },
    /// The DMs pinned on this device, as it remembers them.
    SetPinned(Vec<String>),
    /// Close a Discord DM; it comes back when either side writes.
    CloseDm(String),
    /// Show the selected DM's pinned messages, or stop.
    ShowPins(bool),
    /// The pointer went over a message's reaction, by item and key, or left
    /// it.
    HoverReaction(Option<(String, String)>),
    /// Open the GIF picker, or close it.
    OpenGifs,
    CloseGifs,
    /// The GIF picker's search field, after a pause in typing.
    SearchGifs(String),
    /// Show one of the GIF picker's views.
    ShowGifs(GifView),
    /// Search for a trending term from the GIF picker's home.
    SearchGifCategory(String),
    /// The pictures of the GIFs on screen or about to be, with the size to
    /// decode each at, and whether the list is scrolled near its end.
    GifsShown {
        shown: Vec<(String, u32, u32)>,
        near_end: bool,
    },
    /// Send a GIF, by its page, or with `insert` put it in the composer.
    PickGif {
        url: String,
        insert: bool,
    },
    /// Add a GIF to the favourites, by its page, or take it out.
    FavoriteGif(String),
    /// The same for a message's GIF, by item and attachment.
    FavoriteMessageGif {
        item: String,
        index: usize,
    },
    /// Load the favourite GIFs, if they haven't, as a star is about to be
    /// used.
    LoadFavoriteGifs,
    /// Open the sticker picker, or close it.
    OpenStickers,
    CloseStickers,
    /// The pictures of the picker's tiles in sight, by their addresses.
    StickersShown(Vec<String>),
    /// The sticker picker's search field: the stickers whose names hold it.
    SearchStickers(String),
    /// Send a sticker, by its id, as a message of its own.
    PickSticker(String),
    /// Star an emoji among the Discord account's favourites, or let it go, by
    /// the name Discord's settings keep it by: a custom emoji's id, or a
    /// Unicode emoji's Discord name.
    FavoriteEmoji(String),
    /// Pictures the picker draws that are not on screen, by address, which it
    /// shows once they come.
    WantedPictures(Vec<String>),
    /// Keep a sticker among the favorites, or let it go, by its id.
    FavoriteSticker(String),
    /// Open a message's Reactions window, by item, on the reaction `key`,
    /// or the one most reacted with.
    ShowReactions {
        item: String,
        key: Option<String>,
    },
    CloseReactions,
    /// Show who reacted with another of the window's reactions.
    ShowReactors(String),
    /// Load the window's next page of people.
    MoreReactors,
    /// Remove someone's reaction in the window, by user id: this
    /// account's, or as a moderator anyone's.
    RemoveReactor(String),
    /// Show the open Discord channel's list of its threads, or close it.
    ShowThreads(bool),
    /// Search the list's threads by name; an empty query shows the list.
    SearchThreads(String),
    /// Load the list's next page of archived threads.
    MoreThreads,
    /// Search the forum's posts by title; an empty query shows them all.
    SearchPosts(String),
    /// The forum's list of posts scrolled near its end: load more of them.
    MorePosts,
    /// Toggle a tag filter chip on the open forum.
    ToggleForumTag(String),
    /// Override post sort order on the open forum (`true` = newest created, `false` = recent activity).
    SetForumSort(bool),
    /// Switch between list and gallery view on the open forum.
    SetForumGallery(bool),
    /// Open the form for a post in the forum on screen.
    NewPost,
    /// Write the form's title or message.
    WriteNewPost {
        title: Option<String>,
        body: Option<String>,
    },
    /// Give the post a tag, by id, or take it away.
    TogglePostTag(String),
    /// Make the post the form describes.
    CreatePost,
    /// Close the form, asking first if something was written; close it
    /// anyway; or go back to it.
    CloseNewPost,
    LeaveNewPost,
    StayInNewPost,
    /// Open the "New Thread" form beside the open channel: from a message,
    /// by item, or from none.
    NewThread {
        message: Option<String>,
        from: ThreadFrom,
    },
    /// Write the form's name or first message, or choose a private thread.
    WriteNewThread {
        name: Option<String>,
        body: Option<String>,
    },
    SetThreadPrivate(bool),
    /// Start the thread the form describes.
    CreateThread,
    /// Close the form, asking first if something was written; close it
    /// anyway; or go back to it.
    CloseNewThread,
    LeaveNewThread,
    StayInNewThread,
    /// Search the selected DM's messages, or a server channel's server;
    /// an empty query ends the search.
    Search(String),
    /// Search with user IDs bound by picking filter suggestions.
    SearchWithBindings {
        query: String,
        bindings: Vec<chat::SearchUserBinding>,
    },
    /// Repeat the active saved search in the currently selected room or server.
    SearchHere,
    /// Explicitly closes and clears the saved search session.
    CloseSearch,
    /// Ask Discord for server members matching a search filter prefix (`from:`/`mentions:`).
    SearchFilterMembers(String),
    /// Report the currently visible `[start, end)` result indices so previews load lazily.
    SearchViewport {
        start: usize,
        end: usize,
    },
    /// Report visible `[start, end]` member-list row indices so rows past the
    /// first 100 are subscribed lazily.
    MembersViewport {
        start: usize,
        end: usize,
    },
    /// Load the next page of the search's results.
    MoreResults,
    /// Navigate directly to a 1-based page of search results (using LRU cache or one HTTP request).
    SearchPage(u32),
    /// Jump to a 1-based search page parsed from the quick page-jump input.
    SearchStartAt(String),
    /// Jump directly to a 1-based result index `#N` in the active search.
    SearchJumpResult(String),
    /// Set or clear the custom status line under a Discord voice channel.
    SetVoiceChannelStatus {
        room: String,
        status: Option<String>,
    },
    /// Send a recorded OggOpus voice message to `room`.
    SendVoiceMessage {
        room: String,
        expected_account: Option<String>,
        expected_generation: Option<u64>,
        ogg: Vec<u8>,
        duration_secs: f64,
        waveform: String,
    },
    /// Manually mark a message (and everything after it) unread in `room`.
    MarkUnread {
        room: String,
        message: String,
    },
    /// Lazily resolve inline `discord.gg/...` invite codes visible in chat messages.
    ResolveMessageInvites(Vec<String>),
    /// Join or open a server from an inline message invite card.
    JoinInviteCard(String),
    /// Alt-hover read-only preview of a server text channel (never marks read).
    PeekChannel(String),
    /// Dismiss any active Alt-hover channel preview.
    ClosePeek,
    /// Fetch or refresh the hover preview thumbnail of a live Go Live stream.
    FetchStreamPreview {
        room: String,
        user: String,
        version: u64,
    },
    /// Clear the active hover stream preview and cancel any in-flight fetch.
    ClearStreamPreview,
    /// Open the picker that adds friends to the selected DM, look among
    /// them, choose a friend or unchoose them, add those chosen, or close it.
    OpenAddPeople,
    AddPeopleQuery(String),
    ChoosePerson(String),
    AddPeople,
    CloseAddPeople,
    /// Mute a Discord DM, or unmute it.
    MuteDm {
        room: String,
        muting: chat::Muting,
    },
    /// Change this account's notification settings for a Discord server, by
    /// its server id, or for a channel or category in it, by its room id.
    ChangeNotifications {
        place: String,
        change: chat::NotificationChange,
    },
    /// Pin a Discord server's channel, by its room id, to the top of its
    /// channel list, or unpin it with `pinned` false.
    PinChannel {
        room: String,
        pinned: bool,
    },
    /// Move a Discord server's channel or category, by its room id, where
    /// dropping it in the channel list lands it; see
    /// [`Application::landing`].
    MoveChannel {
        room: String,
        landing: Landing,
    },
    /// Answer whether a channel dragged into a category takes its
    /// permissions: with `Some(sync)` it moves, and with none it stays.
    AnswerMoveSync(Option<bool>),
    /// Add a Discord server's channel or category, by its room id, to the
    /// channel list that shows only those this account follows, or remove
    /// it with `follow` false.
    FollowChannel {
        room: String,
        follow: bool,
    },
    /// Show every channel of a Discord server, by its server id, or with
    /// `show` false only those this account follows.
    ShowAllChannels {
        server: String,
        show: bool,
    },
    /// Join a Discord thread, by its room id, or leave it with `join` false,
    /// from the menu Discord's client names `location`.
    JoinThread {
        room: String,
        join: bool,
        location: &'static str,
    },
    /// Open the invite dialog of a Discord server, by its server id, or of
    /// a channel, by its room id, which makes a link at once; make another
    /// that lasts `max_age` seconds, 0 for good, and works `max_uses`
    /// times, 0 for any number; or close it.
    OpenInvite(String),
    MakeInvite {
        max_age: u32,
        max_uses: u32,
    },
    CloseInvite,
    /// Send a Discord user an invite to a server, by its server id, from
    /// their menu's Invite to server submenu.
    InviteToServer {
        user: String,
        server: String,
    },
    /// Open Join a Server; look up the invite in what was typed or pasted
    /// into it; open it for a clicked invite link, by its code; join by
    /// the invite it shows, or open the server for a member; open the
    /// official invite page in browser (captcha / fallback); or close it.
    OpenJoinServer,
    FindInvite(String),
    OpenInviteLink(String),
    JoinServer,
    OpenJoinCaptcha,
    CloseJoin,
    /// Open, edit, submit, open in browser, or close a server's membership
    /// verification (rules screening / application) form.
    OpenVerificationForm(String),
    ReloadVerificationForm,
    SetVerificationTerms {
        index: usize,
        agreed: bool,
    },
    SetVerificationText {
        index: usize,
        text: String,
    },
    SetVerificationChoice {
        index: usize,
        choice: usize,
    },
    SubmitVerificationForm,
    OpenVerificationInBrowser,
    CloseVerificationForm,
    /// Open a clicked authorization link, by its query; pick the
    /// server it installs to, by its Discord id; authorize it; or
    /// close its dialog.
    OpenOAuthLink(String),
    ChooseOAuthGuild(String),
    AuthorizeOAuth,
    CloseOAuth,
    /// Open a clicked scheduled-event link, by its server and event
    /// ids; mark this account interested in the event it shows, or no
    /// longer interested; or close its dialog.
    OpenEventLink {
        guild: String,
        event: String,
    },
    ToggleEventInterest,
    CloseEvent,
    /// Open a clicked gift link, by its code; redeem the gift it
    /// shows, when asked; open it in the browser, for a gift only Discord
    /// can redeem; or close its dialog.
    OpenGiftLink(String),
    RedeemGift,
    OpenGiftInBrowser,
    CloseGift,
    /// Open the dialog that makes a channel of this kind, from a Discord
    /// server's menu, by its server id, or one like a channel in its
    /// category, from the channel's menu, by its room id.
    NewChannel {
        place: String,
        kind: chat::ChannelKind,
    },
    /// Open a Discord channel's or category's dialog from its menu, which
    /// copies or deletes it; carry it out with what was written, making one
    /// of `kind` where the dialog chooses; or close it.
    AskChannel(ChannelAsk),
    /// Open a Discord channel's or category's settings, by its room id;
    /// what they were given.
    OpenChannelSettings(String),
    ChannelSettings(ChannelInput),
    SaveChannel {
        kind: chat::ChannelKind,
        settings: chat::ChannelSettings,
    },
    CloseChannelDialog,
    /// Ask before leaving a Discord server, by its server id, or a group
    /// DM, by its room id; tick or untick leaving the group without telling
    /// its other members; leave the one asked about; or stay.
    AskLeaveServer(String),
    AskLeaveGroup(String),
    ToggleSilentLeave,
    Leave,
    CloseLeave,
    /// Open the editor of this account's main Discord profile, or of its
    /// profile in a Discord server, by its server id or one of its
    /// channels' room ids; change a text in it; read a picture chosen for
    /// its avatar or banner; go back to the fallback's; save what changed;
    /// open Discord's Nitro page, which some fields take; or close it.
    EditProfile,
    EditServerProfile(String),
    WriteProfile {
        field: ProfileText,
        text: String,
    },
    PickProfilePicture {
        kind: chat::ProfilePicture,
        path: PathBuf,
    },
    ResetProfilePicture(chat::ProfilePicture),
    /// Undo every change in the profile editor, as its bar's Reset does.
    UndoProfileEdits,
    SaveProfile,
    UnlockNitro,
    CloseProfileEditor,
    /// Open a Discord server's settings, by its server id or one of its
    /// channels' room ids; go to another page; change a text of the page,
    /// read a picture chosen for the server or remove one; undo or save
    /// what changed, as the bar's Reset and Save Changes do; or close
    /// them. Leaving a page with unsaved changes shakes the bar instead.
    OpenServerSettings(String),
    ServerSettingsSection(chat::SettingsSection),
    WriteServerSetting {
        field: SettingsText,
        text: String,
    },
    ToggleServerSetting(SettingsToggle),
    ChooseServerSetting(SettingsChoice),
    PickServerPicture {
        kind: chat::ServerPicture,
        path: PathBuf,
    },
    RemoveServerPicture(chat::ServerPicture),
    UndoServerSettings,
    SaveServerSettings,
    CloseServerSettings,
    /// Something done on Roles in a server's settings.
    Roles(RoleInput),
    /// Something done on Emoji in a server's settings.
    Emoji(EmojiInput),
    /// Something done on Stickers in a server's settings.
    Stickers(StickerInput),
    /// Something done on Members in a server's settings.
    Members(MemberInput),
    /// Something done in Delete Server's or Transfer Ownership's dialog.
    Ownership(OwnershipInput),
    /// Something done on Invites in a server's settings.
    Invites(InviteInput),
    /// Something done on Bans in a server's settings.
    Bans(BanInput),
    /// Something done on Audit Log in a server's settings.
    AuditLog(AuditInput),
    /// Answer the two-factor prompt: use another method, or with none
    /// list them; write the code; have Discord text it again; confirm; or
    /// cancel, which fails the request waiting on it.
    ChooseMfa(Option<chat::MfaMethod>),
    WriteMfa(String),
    ResendMfa,
    ConfirmMfa,
    CancelMfa,
    /// Change how the Discord account stands with someone. Unfriending and
    /// blocking ask first, through [`Action::AskPerson`].
    ChangeRelationship {
        user: String,
        change: chat::RelationshipChange,
    },
    /// Open a dialog about a Discord user, from their DM's menu; carry out
    /// what it asks for, with the note or nickname written; or close it.
    AskPerson {
        user: String,
        ask: PersonAsk,
    },
    AnswerPerson(String),
    /// Save this account's note on a Discord user, as the full profile's
    /// note field does; empty removes it.
    SaveNote {
        user: String,
        note: String,
    },
    ClosePersonDialog,
    // A server member's menu; see `members.rs`.
    /// Put a mention of someone in the open channel's composer.
    MentionPerson(String),
    /// Open the DM with someone and start its call, starting the DM first
    /// with a friend Yapfast has none with.
    CallPerson(String),
    /// Open a dialog about a member of a Discord server, by its server id
    /// or one of its channels' room ids, when this account may. With
    /// [`PersonAsk::ServerNickname`] and this account's own id it changes
    /// its own nickname there.
    AskMember {
        place: String,
        user: String,
        ask: PersonAsk,
    },
    /// Choose a timeout's length or how much a ban deletes, by its index in
    /// [`TIMEOUT_TIMES`] or [`BAN_HISTORY`].
    ChoosePersonOption(usize),
    /// Give a member a role or take it away, or end their timeout, when this
    /// account may; the rest of [`chat::MemberChange`] goes through
    /// [`Action::AskMember`].
    ChangeMember {
        place: String,
        user: String,
        change: chat::MemberChange,
    },
    /// Open the dialog that adds a friend by Discord username, send the
    /// request, or close it.
    OpenAddFriend,
    AddFriend(String),
    CloseAddFriend,
    /// Link a Discord account by QR code, or start again with a new code;
    /// link one with a pasted token; open the captcha Discord asked for
    /// again; stop linking; or forget the linked account on this device.
    LinkDiscord,
    LinkDiscordToken(String),
    OpenDiscordCaptcha,
    CancelDiscordLink,
    UnlinkDiscord,
    /// Open or close the Manage Accounts modal, start/cancel adding a secondary
    /// Discord account, switch the active Discord account, or log out an account.
    OpenManageAccounts,
    CloseManageAccounts,
    StartAddAccount,
    CancelAddAccount,
    SwitchDiscordAccount(String),
    LogoutDiscordAccount(String),
    /// Step to the previous (`-1`) or next (`+1`) selectable channel in the
    /// current server/DM list, or server/DM home in the rail.
    StepChannel(i32),
    StepServer(i32),
    /// Open the custom status dialog, set the status, clear it, or close it.
    /// The emoji is a Unicode one or a custom one's `:name:`, which needs Nitro.
    OpenStatusEditor,
    SetCustomStatus {
        emoji: Option<String>,
        text: String,
        clear_after: ClearAfter,
    },
    ClearCustomStatus,
    CloseStatusEditor,
    /// Set the Discord status: `online`, `idle`, `dnd` or `invisible`.
    SetStatus(String),
    /// Share the game the Discord account plays, or stop.
    ShowGame(bool),
    /// Set how loud the Discord account's soundboard plays, on its slider
    /// from 0 to 100.
    SoundboardVolume(f32),
    /// List the sounds the Discord account may join calls with.
    LoadSoundCatalog,
    /// Set the Discord account's join sound for `server`, or for every
    /// server, to the sound with this id, or take it away.
    SetJoinSound {
        server: Option<String>,
        sound: Option<String>,
    },
    /// Nobody has used Yapfast since then, in Unix milliseconds, or someone is
    /// using it again; and whether that may show Discord idle.
    Inactive {
        since: Option<u64>,
        show_idle: bool,
    },
    ConfirmVoiceSwitch,
    CancelVoiceSwitch,
    /// Join a DM/group call (asking confirmation if switching calls) and watch `user`'s stream.
    WatchCallStream {
        room: String,
        user: String,
    },
    /// Someone in a voice channel was clicked in the channel list, by
    /// user id: watch their stream, joining the call first, which asks if
    /// it isn't joined yet; or, with only a camera on, show the call.
    ShowVoicePerson {
        room: String,
        user: String,
    },
    DismissVoiceError,
    Voice(voice::Command),
    /// Turn the microphone on as a call connects, as a preference asks; quietly,
    /// since joining already made a sound.
    UnmuteOnJoin,
    /// Deafen as a call connects, as a preference asks; quietly too.
    DeafenOnJoin,
    /// Deafen on join while remembering whether the mic should stay muted on undeafen.
    DeafenOnJoinRemember {
        muted_before: bool,
    },
    /// Enable or disable the experimental Fake Deafen plugin, clearing active or pending state when disabled.
    SetFakeDeafenPlugin(bool),
    /// Toggle Fake Deafen based on the latest desired target rather than a stale voice snapshot.
    ToggleFakeDeafen,
    /// List Discord channels this account can't see, locked.
    ShowHiddenChannels(bool),
    /// Whether new replies notify the person they reply to.
    ReplyPing(bool),
    /// Switch whether the reply being written notifies its author: in the
    /// thread beside's composer, or the selected room's.
    ToggleReplyPing {
        aside: bool,
    },
    /// Take tracking parameters out of links in sent messages.
    StripTracking(bool),
    /// Turns nameplates off, or on again.
    HideNameplates(bool),
    /// Leave out messages from people this account blocked, rather than
    /// collapsing them.
    HideBlocked(bool),
    ShowBlocked(bool),
    /// Whether a call from someone's menu starts without asking first.
    SkipCallPrompt(bool),
    /// The window gained or lost focus.
    WindowFocused(bool),
    /// Hides or shows the cards in the member list's Activity panel.
    ActivityCardsHidden(bool),
    /// A tab of the full profile opened.
    OpenProfileTab(ProfileTab),
    /// The account's card opened: ask for its own profile, which it draws from.
    LoadOwnProfile,
    /// Pick the server whose tag to wear in the profile editor; empty for none.
    ChooseServerTag(String),
    /// Set the name style from its window; colours are hex, joined by commas.
    ChooseNameStyle {
        font: u8,
        effect: u8,
        colours: String,
    },
    /// The profile editor's wishlist tab opened.
    OpenWishlist,
    /// Which cosmetics show, from Settings → Appearance → Profiles. What's
    /// shown loses what's turned off at once; what's turned on shows as its
    /// pictures arrive, and a profile's effect once the profile is fetched
    /// again.
    SetCosmetics(Cosmetics),
    /// Mark Discord channels read on Discord when reading them in Yapfast.
    SyncDiscordReads(bool),
    /// Accept the selected Discord message request, or ignore it.
    AnswerRequest(bool),
    /// Show the profile of a member of the selected room, as a card beside
    /// the member list or large.
    ShowProfile {
        user: String,
        large: bool,
    },
    /// Ask Discord what a server's card shows, for the card an emoji of it
    /// opens: how many of its members are online, and whether Discover lists
    /// it. Nothing is asked twice for the same server.
    PreviewServer(String),
    /// Show the profile of the other person in a one-to-one DM, large.
    ShowDmProfile(String),
    /// Show the profile of a friend a profile lists as mutual, by Discord
    /// user id: as a card, or large.
    ShowFriendProfile {
        user: String,
        large: bool,
    },
    /// Show the open profile card large.
    EnlargeProfile,
    CloseProfile,
    /// Show the members of a role mentioned in a message, or stop.
    ShowRole(String),
    CloseRole,
}

/// An adapter executes these effects with the shared backend, then applies its events.
pub enum Effect {
    Start(chat::Start),
    Backend(Command),
    /// Notify the person of a new message, if they aren't looking at Yapfast.
    Notify(chat::Alert),
    /// Play one of Yapfast's sounds, as the person set them.
    Sound(crate::sounds::Sound),
    /// Play a local confirmation when this account starts or stops sharing.
    OwnStreamSound(crate::sounds::Sound),
    /// List the system's audio devices for the preview, then report them
    /// through [`Application::preview_devices`].
    ListDevices,
    /// Link a Discord account by QR code, with `crate::discord_link::run`,
    /// reporting through `Application::linking`; this replaces any linking
    /// under way. The same with a pasted token. Stop linking.
    LinkDiscord,
    LinkDiscordToken(String),
    StopDiscordLink,
    /// Open this web page in the browser.
    OpenPage(String),
    /// Put this picture, a file as it was downloaded, on the clipboard.
    CopyPicture(Vec<u8>),
    /// Film for a preview call with the camera with this id, or the first,
    /// into this feed; or stop filming.
    PreviewCamera(Option<(Option<String>, crate::picture::Feed)>),
    /// Run a background HTTP translation request and report via `Action::TranslationReady`.
    TranslateMessage {
        request_id: u64,
        room: String,
        item: String,
        text: String,
        target_lang: String,
    },
    /// Prompt for a local `.html` / `.md` save path and write exported chat history.
    ExportChat(crate::export::ChatExportData),
}

/// A timeline as the app state holds it, sharing its messages.
type TimelineArc = Arc<Vec<Arc<ChatMessage>>>;

/// The Discord account's emoji, as the picker lists them: custom emoji's ids
/// and Unicode emoji's Discord names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordEmojiLists {
    /// In the order the account favourited them.
    pub favorites: Vec<String>,
    /// Those it uses in messages and those it reacts with, as its clients rank
    /// them when they came, the most used lately first.
    pub frequent: Vec<String>,
    pub reactions: Vec<String>,
}

#[cfg(feature = "discord")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiscordSessionGen(u64);

#[cfg(feature = "discord")]
impl Default for DiscordSessionGen {
    fn default() -> Self {
        Self(1)
    }
}

#[derive(Default)]
pub struct Application {
    pub state: AppState,
    #[cfg(feature = "discord")]
    discord_generation: DiscordSessionGen,
    #[cfg(feature = "discord")]
    next_discord_generation: DiscordSessionGen,
    call_intent: Option<calls::CallIntent>,
    search_request: u64,
    peek_request: u64,
    stream_preview_request: u64,
    peek_cache: std::collections::VecDeque<(String, u64, Vec<ChatMessage>)>,
    next_report_request: u64,
    feed_asks: activity_panel::FeedAsks,
    /// The lists from Matrix; `state` shows them with Discord's.
    matrix_rooms: Vec<Arc<ChatRoom>>,
    matrix_servers: Vec<Arc<ChatServer>>,
    #[cfg(feature = "discord")]
    discord: Option<Arc<yapfast_discord::service::Snapshot>>,
    /// Discord's lists, made from `discord`.
    #[cfg(feature = "discord")]
    discord_index: discord::Index,
    last_selected: HashMap<Navigation, String>,
    samples: HashMap<String, Vec<Arc<ChatMessage>>>,
    /// How often this device added each reaction.
    reaction_uses: HashMap<String, u32>,
    /// Pictures asked for once; they aren't asked for again.
    requested_pictures: HashSet<String>,
    /// Custom emoji pictures the picker asked for and let go of before they
    /// came: their downloads were called off, and one that comes all the same
    /// isn't kept.
    let_go_emoji: HashSet<String>,
    /// The profile effects' pictures in `AppState::pictures`.
    effect_pictures: Vec<String>,
    /// Forwards sent, until each conversation they went to answers.
    forwards: Vec<ForwardSent>,
    /// The selected room's timeline with the blocked messages
    /// [`AppState::hide_blocked`] left out, to show them again.
    /// Kept with the timeline shown from it, so it's used only while that
    /// still shows.
    with_blocked: Option<(TimelineArc, TimelineArc)>,
    aside_with_blocked: Option<(TimelineArc, TimelineArc)>,
    /// The timeline whose pictures were asked for, so an unchanged one isn't
    /// gone through again.
    pictured_timeline: Arc<Vec<Arc<ChatMessage>>>,
    visible_messages: Vec<String>,
    /// How many pictures other than custom emoji were kept the last time
    /// those off screen went.
    pictures_kept: usize,
    /// Decoded bytes of non-emoji pictures currently in `AppState::pictures`.
    non_emoji_picture_bytes: usize,
    /// Decoded bytes of non-emoji pictures remaining protected after the last trim,
    /// preventing redundant O(N) trims on every arrival while on-screen media stays large.
    pictures_kept_bytes: usize,
    /// Decoded bytes of large banners added since the last off-screen trim.
    large_banner_arrivals: usize,
    /// How many of the pictures kept are custom emoji, which stay.
    emoji_pictures: usize,
    /// Custom emoji pictures queued for the disk cache this session. Shared by
    /// startup and the picker, so neither repeats the other's work, and emoji
    /// added by a later snapshot are fetched too.
    #[cfg(feature = "discord")]
    emoji_prefetched: HashSet<String>,
    /// The current emoji list was checked: searches and reflows need not
    /// rebuild every server's emoji just to discover there is nothing new.
    #[cfg(feature = "discord")]
    emoji_cache_current: bool,
    /// The server icons fetched ahead, so each is fetched once.
    #[cfg(feature = "discord")]
    server_icons_prefetched: HashSet<String>,
    /// Names searched for in the selected room, lowercased.
    searched: HashSet<String>,
    /// A conversation to open once it's listed, such as a DM just started.
    pending_open: Option<String>,
    /// The message to show once its unlisted thread opens.
    pending_jump: Option<(String, String)>,
    /// A thread to show beside the selected channel once it's listed.
    pending_aside: Option<String>,
    /// A thread just started, whose first message, its draft, goes once
    /// it shows beside its channel.
    first_message: Option<String>,
    /// The items in or near the thread beside's view, as last reported.
    aside_visible: Vec<String>,
    /// The thread beside's timeline as its pictures were last asked for.
    pictured_aside: Arc<Vec<Arc<ChatMessage>>>,
    /// A DM with a friend is starting, to open once it has.
    starting_dm: bool,
    /// Its call starts once it opens, as [`Action::CallPerson`] asks.
    pending_call: bool,
    /// What [`Action::MessageFromProfile`] sends once its DM opens.
    pending_message: Option<PendingMessage>,
    /// The composer text of the message being sent, which `Event::SendResult` clears
    /// once sent; the backend has it with its mentions in the network's form.
    sent_draft: Option<String>,
    /// Quick-sent GIF (`(room, url)`) so `SendRefused` does not stuff a raw GIF
    /// URL into the channel's text draft and `SendResult` leaves `sent_draft` intact.
    quick_sent_gif: Option<(String, String)>,
    /// FIFO eviction order for `state.server_previews`.
    server_preview_order: std::collections::VecDeque<String>,
    /// The files sent with it, which leave the composer once sent.
    sent_files: Vec<PathBuf>,
    /// Tracks whether the Fake Deafen plugin was explicitly disabled so stale in-flight
    /// activations cannot stick after disabling the toggle.
    fake_deafen_plugin_disabled: bool,
    /// Desired Fake Deafen target while waiting for `Event::Voice` confirmation so rapid
    /// toggles alternate reliably instead of reading a stale snapshot.
    fake_deafen_desired: Option<bool>,
    /// Room where the user explicitly chose "Mark as Unread", suppressing auto-ack
    /// until they switch rooms or send a message.
    manual_unread_room: Option<String>,
    /// The message [`Action::Jump`] or [`Action::JumpToUnread`] brings into
    /// view once the timeline has it.
    seeking: Option<Seeking>,
    /// The messages around one were asked for. Until they come, the
    /// selected room's timelines are of what showed before, and are left.
    focusing: bool,
    /// The last message read in the selected room when it was opened, while
    /// the first message after it is still to be found, and whether the
    /// messages around it were asked for.
    read_marker: Option<(String, bool)>,
    /// What shows is what was kept, with the newest page on its way, so the
    /// "New" divider isn't placed yet: see [`chat::Direction::Kept`].
    divider_waits: bool,
    /// [`AppState::seen`] is still to be checked against the selected room's
    /// timeline, once it comes.
    placing_seen: bool,
    /// Discord channels shown lately, newest last: their timeline and
    /// member list as they were left, shown again at once on going back
    /// while the backend sends them afresh.
    shown: Vec<Shown>,
    /// Last member-list viewport chunk range sent for the open channel.
    last_member_range: Option<(String, usize, usize)>,
    translate_cache: crate::translate::TranslateCache,
    translate_request: u64,
    translation_owner: Option<(String, u64)>,
    translate_in_flight: HashMap<u64, translate::PendingTranslation>,
    /// Bounded pending queue `(room, item, source_text)` for channel auto-translate.
    translate_pending: std::collections::VecDeque<(String, String, String)>,
    translate_order: std::collections::VecDeque<String>,
    auto_translated_items: HashSet<String>,
    export_request: u64,
    export_epoch: Arc<std::sync::atomic::AtomicU64>,
    history_request: u64,
    requested_history: Option<(String, String)>,
    pending_export: Option<export::PendingExport>,
}

/// A message to someone, held until their DM is open and ready to send.
struct PendingMessage {
    user: String,
    text: String,
    /// Their DM showed; the message is dropped if something else shows
    /// before it sends.
    shown: bool,
}

struct Seeking {
    item: String,
    /// Bring it in view as the first unread message, without highlighting it.
    unread: bool,
}

struct Shown {
    room: String,
    messages: Arc<Vec<Arc<ChatMessage>>>,
    members: Option<Result<Vec<ChatMember>, &'static str>>,
}

/// Discord channels whose last view is kept, as many as the Discord side
/// keeps loaded.
const SHOWN: usize = discord::KEPT_CHANNELS;
/// DM pictures downloaded for the list. An account can have hundreds of
/// DMs, and the ones further down keep their initials.
const LISTED_PICTURES: usize = 150;
/// Server icons and avatars kept beyond those on screen. One is 64 KB
/// decoded, and the window keeps a copy of each it shows. The rail, the DMs
/// listed, a member list and a timeline show a few hundred at most.
const KEPT_PICTURES: usize = 256;
/// Total decoded RGBA bytes of non-emoji pictures kept across channels and profiles.
const KEPT_PICTURE_BYTES: usize = 10 * 1024 * 1024;
/// Trim off-screen pictures on room switch, profile close, or search close above this size.
const ROOM_SWITCH_TRIM_BYTES: usize = 1024 * 1024;
/// A few banners can outweigh hundreds of avatars before the count limit trips.
const LARGE_BANNER_BYTES: usize = 256 * 1024;
const LARGE_BANNER_TRIM_BYTES: usize = 4 * 1024 * 1024;
/// Timeline rows either side of those on screen whose avatars stay when
/// pictures go.
const PICTURED_AROUND: usize = 30;

/// Where the messages on screen are in `timeline`: from the first to the
/// last of `visible`, the items the timeline said show; none before it said,
/// or once they've gone.
fn visible_range(
    timeline: &[Arc<ChatMessage>],
    visible: &[String],
) -> Option<std::ops::RangeInclusive<usize>> {
    let (first, last) = visible.first().zip(visible.last())?;
    let first = timeline.iter().position(|message| &message.item == first)?;
    let last = timeline.iter().position(|message| &message.item == last)?;
    (first <= last).then_some(first..=last)
}

/// The server icons and avatars on screen: the rail, the first DMs listed,
/// the people in the listed voice channels, the call, `timeline` and the
/// member list, profiles and people to start a DM with, with the server tags
/// and role icons by their names.
fn pictures_on_screen<'a>(
    state: &'a AppState,
    timeline: &'a [Arc<ChatMessage>],
    list_avatars: bool,
) -> impl Iterator<Item = &'a str> {
    let cosmetics = state.cosmetics;
    state
        .servers
        .iter()
        .filter(move |_| list_avatars)
        .filter_map(|server| server.icon.as_deref())
        .chain(match &state.navigation {
            Navigation::Server(id) => state
                .servers
                .iter()
                .find(|server| &server.id == id)
                .and_then(|server| server.banner.as_deref()),
            Navigation::DirectMessages => None,
        })
        .chain(state.account_avatar.as_deref())
        .chain(cosmetics.decoration(state.account_decoration.as_deref()))
        .chain(
            state
                .account_profile
                .iter()
                .filter_map(|profile| profile.banner.as_deref()),
        )
        .chain(
            state
                .account_nameplate
                .as_ref()
                .filter(|_| !state.hide_nameplates)
                .map(|plate| &*plate.picture),
        )
        .chain(
            list_avatars
                .then(|| state.scoped_rooms())
                .into_iter()
                .flatten()
                .flat_map(move |room| {
                    [
                        room.avatar.as_deref(),
                        cosmetics.decoration(room.decoration.as_deref()),
                        tag_badge(cosmetics, &room.tag),
                    ]
                })
                .flatten()
                .take(LISTED_PICTURES),
        )
        .chain(
            state
                .selected_room()
                .and_then(|room| room.avatar.as_deref()),
        )
        // A DM's row shows its nameplate only selected or under the pointer.
        .chain(
            state
                .selected_room()
                .filter(|_| !state.hide_nameplates)
                .and_then(|room| room.nameplate.as_ref())
                .map(|plate| &*plate.picture),
        )
        .chain(
            state
                .friend_requests
                .iter()
                .filter(move |_| list_avatars)
                .filter(|_| state.navigation == Navigation::DirectMessages)
                .filter_map(|request| request.avatar.as_deref()),
        )
        .chain(
            state
                .friends
                .iter()
                .filter(move |_| list_avatars)
                .filter(|_| state.dm_screen == Some(DmScreen::Friends))
                .filter_map(|friend| friend.avatar.as_deref()),
        )
        .chain(state.server_settings.iter().flat_map(|settings| {
            let (first, second) = match &settings.page {
                Some(server_settings::Page::Profile(page)) => (page.original.icon.as_deref(), None),
                Some(server_settings::Page::BoostPerks(page)) => (
                    page.original.banner.as_deref(),
                    page.original.splash.as_deref(),
                ),
                Some(
                    server_settings::Page::Engagement(_)
                    | server_settings::Page::Emoji(_)
                    | server_settings::Page::Stickers(_)
                    | server_settings::Page::Members(_)
                    | server_settings::Page::Roles(_)
                    | server_settings::Page::Invites(_)
                    | server_settings::Page::Safety(_)
                    | server_settings::Page::AuditLog(_)
                    | server_settings::Page::Bans(_),
                )
                | None => (None, None),
            };
            // The page of Bans shown.
            let banned = match &settings.page {
                Some(server_settings::Page::Bans(page)) => page.on_page(),
                _ => vec![],
            }
            .into_iter()
            .map(|ban| ban.user.avatar.as_str());
            // The page of Members shown, and Invites' inviters.
            let listed = match &settings.page {
                Some(server_settings::Page::Members(page)) => page.on_page(),
                _ => &[],
            }
            .iter()
            .map(|member| member.person.avatar.as_str());
            let inviters = match &settings.page {
                Some(server_settings::Page::Invites(page)) => page.invites.as_slice(),
                _ => &[],
            }
            .iter()
            .filter_map(|invite| invite.inviter.as_ref())
            .map(|inviter| inviter.avatar.as_str());
            // Audit Log's moderators, beside its rows and in its user
            // filter.
            let logged = match &settings.page {
                Some(server_settings::Page::AuditLog(page)) => Some(page),
                _ => None,
            };
            let moderators = logged
                .into_iter()
                .flat_map(|page| page.actors.iter().map(|(_, user)| user.avatar.as_str()))
                .filter(|avatar| !avatar.is_empty());
            // Emoji and their uploaders; stickers and theirs.
            let emojis = match &settings.page {
                Some(server_settings::Page::Emoji(page)) => page.emojis.as_slice(),
                _ => &[],
            }
            .iter()
            .flat_map(|emoji| {
                let uploader = emoji.user.as_ref().map(|user| user.avatar.as_str());
                [Some(emoji.picture.as_str()), uploader]
            })
            .flatten()
            .filter(|url| !url.is_empty());
            let stickers = match &settings.page {
                Some(server_settings::Page::Stickers(page)) => page.stickers.as_slice(),
                _ => &[],
            }
            .iter()
            .flat_map(|sticker| {
                let uploader = sticker.user.as_ref().map(|user| user.avatar.as_str());
                [sticker.picture.as_deref(), uploader]
            })
            .flatten()
            .filter(|url| !url.is_empty());
            // Roles' icons, the open role's members and Add Members' finds.
            let roles = match &settings.page {
                Some(server_settings::Page::Roles(page)) => Some(page),
                _ => None,
            };
            let icons = roles
                .into_iter()
                .flat_map(|page| page.original.roles.iter())
                .filter_map(|role| role.icon.as_deref());
            let members = roles
                .into_iter()
                .flat_map(|page| page.shown_members())
                .map(|member| member.avatar.as_str());
            let found = roles
                .into_iter()
                .flat_map(|page| page.adding.iter())
                .flat_map(|adding| adding.found.iter().chain(&adding.chosen))
                .map(|member| member.avatar.as_str());
            first
                .into_iter()
                .chain(second)
                .chain(icons)
                .chain(emojis)
                .chain(stickers)
                .chain(members)
                .chain(found)
                .chain(banned)
                .chain(listed)
                .chain(inviters)
                .chain(moderators)
        }))
        .chain(state.profile_editor.iter().flat_map(|editor| {
            // The profile's pictures and its fallback's, which show where
            // the profile's are reset.
            editor.profile.iter().flat_map(|profile| {
                [
                    &profile.avatar,
                    &profile.banner,
                    &profile.fallback.avatar,
                    &profile.fallback.banner,
                ]
                .into_iter()
                .filter_map(Option::as_deref)
            })
        }))
        .chain(
            state
                .profile
                .iter()
                .chain(&state.panel_profile)
                .flat_map(move |view| {
                    let profile = &view.profile;
                    let effect = cosmetics.effect(profile.effect.as_deref()).and_then(|sku| {
                        state
                            .profile_effects
                            .iter()
                            .find(|effect| effect.sku == sku)
                    });
                    [&profile.avatar, &profile.banner]
                        .into_iter()
                        .chain(
                            profile
                                .servers
                                .iter()
                                .filter(move |_| view.large)
                                .flat_map(|server| [&server.icon, &server.banner]),
                        )
                        .chain(
                            profile
                                .friends
                                .iter()
                                .filter(move |_| view.large)
                                .map(|friend| &friend.avatar),
                        )
                        .chain(
                            profile
                                .recent
                                .iter()
                                .filter(move |_| view.large && view.activity_open)
                                .map(|entry| &entry.picture),
                        )
                        .chain(
                            profile
                                .widgets
                                .iter()
                                .filter(move |_| view.large && view.board_open)
                                .flat_map(|widget| widget.games.iter().map(|game| &game.icon)),
                        )
                        .chain(
                            match &profile.wishlist {
                                crate::chat::Wishlist::Loaded(items)
                                    if view.large && view.wishlist_open =>
                                {
                                    items.as_slice()
                                }
                                _ => &[],
                            }
                            .iter()
                            .map(|item| &item.picture),
                        )
                        .filter_map(Option::as_deref)
                        .chain(profile_activity_pictures(profile))
                        .chain(cosmetics.decoration(profile.decoration.as_deref()))
                        .chain(tag_badge(cosmetics, &profile.tag))
                        .chain(
                            cosmetics
                                .frame(Some(&profile.frame))
                                .into_iter()
                                .flat_map(|frame| frame.iter().map(|layer| layer.src.as_str())),
                        )
                        .chain(profile.bio_emoji.iter().map(|emoji| emoji.picture.as_str()))
                        // Its layers are asked for when it first plays.
                        .chain(effect.into_iter().flat_map(move |effect| {
                            effect.still.as_deref().into_iter().chain(
                                effect
                                    .layers
                                    .iter()
                                    .filter(move |_| list_avatars)
                                    .map(|layer| layer.src.as_str()),
                            )
                        }))
                        .chain(profile.badges.iter().flat_map(|badge| {
                            std::iter::once(badge.icon.as_str())
                                .chain(badge.level.iter().map(|level| level.picture.as_str()))
                        }))
                }),
        )
        .chain({
            let active_server = match &state.navigation {
                Navigation::DirectMessages => None,
                Navigation::Server(id) => state.servers.iter().find(|server| &server.id == id),
            };
            let hide_muted = active_server.is_some_and(|server| server.hide_muted);
            state
                .rooms
                .iter()
                .map(Arc::as_ref)
                .filter(move |room| {
                    if room.people.is_empty() {
                        return false;
                    }
                    match &state.navigation {
                        Navigation::DirectMessages => room.direct,
                        Navigation::Server(_) => {
                            !room.direct
                                && active_server
                                    .is_some_and(|server| server.channels.contains(&room.id))
                                && !(hide_muted && state.hidden_muted(room))
                                && !(room.unlisted
                                    && room.mentions == 0
                                    && state.selected.as_ref() != Some(&room.id))
                        }
                    }
                })
                .flat_map(|room| &room.people)
                .filter_map(|person| person.avatar.as_deref())
        })
        .chain(
            state
                .rooms
                .iter()
                .map(Arc::as_ref)
                .filter(move |room| {
                    room.incoming
                        || state.selected.as_deref() == Some(room.id.as_str())
                        || state.voice.room.as_deref() == Some(room.id.as_str())
                })
                .filter(|room| room.incoming || !room.people.is_empty() || !room.ringing.is_empty())
                .flat_map(|room| {
                    room.avatar
                        .as_deref()
                        .into_iter()
                        .chain(room.people.iter().filter_map(|p| p.avatar.as_deref()))
                        .chain(room.ringing.iter().filter_map(|p| p.avatar.as_deref()))
                }),
        )
        .chain(
            state
                .voice
                .participants
                .iter()
                .filter_map(|person| person.avatar.as_deref()),
        )
        .chain(
            timeline
                .iter()
                .filter(move |_| list_avatars)
                .flat_map(move |message| {
                    let reply = message
                        .reply
                        .as_ref()
                        .and_then(|reply| reply.avatar.as_deref());
                    let used = message
                        .used
                        .as_ref()
                        .and_then(|used| used.avatar.as_deref());
                    message
                        .avatar
                        .as_deref()
                        .into_iter()
                        .chain(cosmetics.decoration(message.decoration.as_deref()))
                        .chain(reply)
                        .chain(used)
                        .chain(tag_badge(cosmetics, &message.tag))
                })
                .chain(
                    timeline.iter().flat_map(|message| {
                        message.emoji.iter().map(|emoji| emoji.picture.as_str())
                    }),
                ),
        )
        .chain(
            state
                .members
                .iter()
                .filter(move |_| list_avatars)
                .flatten()
                .flatten()
                .chain(&state.found_members)
                .chain(
                    state
                        .role
                        .iter()
                        .filter(move |_| list_avatars)
                        .flat_map(|role| role.members.iter().flatten()),
                )
                .flat_map(move |member| {
                    [
                        member.avatar.as_deref(),
                        cosmetics.decoration(member.decoration.as_deref()),
                        member
                            .nameplate
                            .as_ref()
                            .filter(|_| !state.hide_nameplates)
                            .map(|plate| &*plate.picture),
                        member.group_icon.as_deref(),
                        member.role_icon.as_deref(),
                        tag_badge(cosmetics, &member.tag),
                    ]
                    .into_iter()
                    .flatten()
                }),
        )
        .chain(
            state
                .pins
                .iter()
                .flat_map(|pins| {
                    pins.messages
                        .iter()
                        .filter_map(|r| r.as_ref().ok())
                        .flatten()
                })
                .chain(
                    state
                        .search
                        .iter()
                        .flat_map(|search| search.results.iter().map(|hit| &hit.message)),
                )
                .flat_map(move |message| {
                    message
                        .avatar
                        .as_deref()
                        .into_iter()
                        .chain(message.emoji.iter().map(|emoji| emoji.picture.as_str()))
                }),
        )
        .chain(
            state
                .topic
                .iter()
                .flat_map(|topic| topic.emoji.iter().map(|emoji| emoji.picture.as_str())),
        )
        .chain(
            state
                .new_dm
                .iter()
                .flat_map(NewDm::people)
                .filter_map(|person| person.avatar.as_deref()),
        )
        .chain(activity_panel_pictures(state).filter(move |_| list_avatars))
}

#[cfg(feature = "discord")]
fn profile_activity_pictures(profile: &chat::Profile) -> impl Iterator<Item = &str> {
    profile
        .activities
        .iter()
        .flat_map(|act| [act.large_image.as_deref(), act.small_image.as_deref()])
        .flatten()
}

#[cfg(not(feature = "discord"))]
fn profile_activity_pictures(_profile: &chat::Profile) -> impl Iterator<Item = &str> {
    std::iter::empty()
}

#[cfg(feature = "discord")]
fn activity_panel_pictures(state: &AppState) -> impl Iterator<Item = &str> {
    let in_channel = state
        .selected_room()
        .filter(|room| !room.direct && !room.forum)
        .filter(|_| !state.activity_cards_hidden);
    let room_server =
        in_channel.and_then(|room| discord::parse_room(&room.id).map(|(server, _)| server));
    let people = state
        .activity_people
        .iter()
        .filter(move |(asked, _)| {
            room_server.is_some()
                && discord::parse_room(asked).map(|(server, _)| server) == room_server
        })
        .flat_map(|(_, people)| people.iter())
        .map(|person| &*person.avatar)
        .filter(|url| !url.is_empty());
    let feed = state
        .activity_feed
        .iter()
        .filter(move |_| in_channel.is_some())
        .filter_map(|entry| entry.picture.as_deref());
    let member_activities = state
        .members
        .iter()
        .filter(move |_| in_channel.is_some())
        .flatten()
        .flatten()
        .flat_map(|member| member.activities.iter())
        .flat_map(|activity| {
            [
                activity.large_image.as_deref(),
                activity.small_image.as_deref(),
            ]
            .into_iter()
            .flatten()
        });
    people.chain(feed).chain(member_activities)
}

#[cfg(not(feature = "discord"))]
fn activity_panel_pictures(_state: &AppState) -> impl Iterator<Item = &str> {
    std::iter::empty()
}

/// The address of the picture of a server tag's badge.
fn tag_badge(cosmetics: Cosmetics, tag: &Option<chat::ServerTag>) -> Option<&str> {
    cosmetics.tag(tag.as_ref())?.badge.as_deref()
}

/// Discord's CDN keeps custom emoji under /emojis/.
fn profile_art_visible(state: &AppState, url: &str) -> bool {
    state
        .profile
        .iter()
        .chain(&state.panel_profile)
        .any(|view| {
            view.profile.frame.iter().any(|layer| layer.src == url)
                || view
                    .profile
                    .banner
                    .as_deref()
                    .and_then(chat::moving_banner)
                    .as_deref()
                    == Some(url)
        })
}

fn is_custom_emoji(url: &str) -> bool {
    url.contains("/emojis/")
}

fn animated_collectible_sibling(url: &str) -> Option<String> {
    if let Some(base) = url.strip_suffix("/static")
        && url.contains("/collectibles-shop/")
    {
        return Some(format!("{base}/animated"));
    }
    if url.contains("/avatar-decoration-presets/") && url.contains("passthrough=false") {
        return Some(url.replacen("passthrough=false", "passthrough=true", 1));
    }
    None
}

/// A closed channel's recent message metadata, ready to show on reopening.
/// Preview ownership stays in the backend's shared byte-bounded cache.
/// Rows without previews stay shared with the timeline.
fn shelved(messages: &[Arc<ChatMessage>]) -> Vec<Arc<ChatMessage>> {
    let mut kept = messages[messages.len().saturating_sub(discord::KEPT_MESSAGES)..].to_vec();
    for message in &mut kept {
        if message
            .attachments
            .iter()
            .any(|file| file.preview.is_some())
        {
            for attachment in &mut Arc::make_mut(message).attachments {
                attachment.preview = None;
            }
        }
    }
    kept
}

impl Application {
    /// Current active Discord session generation (monotonically advances across
    /// account switches and logouts so async completions cannot leak across accounts).
    pub fn discord_generation(&self) -> u64 {
        #[cfg(feature = "discord")]
        {
            self.discord_generation.0
        }
        #[cfg(not(feature = "discord"))]
        {
            0
        }
    }

    pub fn dispatch(&mut self, action: Action) -> Vec<Effect> {
        // A keystroke in the composer shows no picture that wasn't on screen.
        let composing = matches!(action, Action::SetDraft(_) | Action::MentionQuery(_));
        let mut effects = self.dispatch_action(action);
        if !composing {
            self.prune_translations();
        }
        effects.extend(self.send_pending_message());
        effects.extend(self.show_panel_profile());
        if !composing {
            effects.extend(self.request_pictures());
        }
        effects
    }

    pub fn apply(&mut self, event: Event) -> Vec<Effect> {
        let mut effects = self.apply_event(event);
        self.check_call_intent();
        self.prune_translations();
        // A DM just started, or a thread asked for, opens once the lists
        // have it.
        if let Some(room) = self
            .pending_open
            .take_if(|room| self.state.rooms.iter().any(|listed| &listed.id == room))
        {
            if let Some((_, item)) = self
                .pending_jump
                .take()
                .filter(|(target, _)| target == &room)
            {
                effects.extend(self.jump_in_room(room.clone(), item));
            } else {
                effects.extend(self.dispatch(Action::Open(room.clone())));
            }
            if std::mem::take(&mut self.pending_call) {
                effects.extend(self.dispatch(Action::RequestJoinVoice(room)));
            }
        }
        if let Some(room) = self
            .pending_aside
            .take_if(|room| self.state.rooms.iter().any(|listed| &listed.id == room))
        {
            effects.extend(self.dispatch(Action::OpenAside(room)));
        }
        effects.extend(self.send_pending_message());
        effects.extend(self.show_panel_profile());
        effects.extend(self.request_pictures());
        effects
    }

    /// Lets a profile effect's pictures go with its card, rather than with
    /// the next trim: each is the size of the card, as much as a few hundred
    /// avatars.
    fn let_go_of_effect_pictures(&mut self) {
        if self.effect_pictures.is_empty() {
            return;
        }
        let state = &self.state;
        let shown: Vec<&str> = state
            .profile
            .iter()
            .chain(&state.panel_profile)
            .filter_map(|view| view.profile.effect.as_deref())
            .filter_map(|sku| {
                state
                    .profile_effects
                    .iter()
                    .find(|effect| effect.sku == sku)
            })
            .flat_map(|effect| effect.pictures())
            .collect();
        let (kept, gone): (Vec<String>, Vec<String>) = std::mem::take(&mut self.effect_pictures)
            .into_iter()
            .partition(|url| shown.contains(&url.as_str()) || profile_art_visible(state, url));
        self.effect_pictures = kept;
        for url in &gone {
            if let Some(removed) = self.state.pictures.remove(url)
                && !is_custom_emoji(url)
            {
                self.non_emoji_picture_bytes = self
                    .non_emoji_picture_bytes
                    .saturating_sub(removed.rgba.len());
            }
            self.requested_pictures.remove(url);
        }
        if !gone.is_empty() {
            self.state.picture_changes += 1;
        }
    }

    /// Asks for the server icons and avatars on screen that weren't asked
    /// for before; see [`pictures_on_screen`]. The timeline, which can hold
    /// thousands of messages, is gone through only when it changed.
    fn request_pictures(&mut self) -> Option<Effect> {
        self.let_go_of_effect_pictures();
        let state = &self.state;
        let timeline = if Arc::ptr_eq(&self.pictured_timeline, &state.messages) {
            &[][..]
        } else {
            visible_range(&state.messages, &self.visible_messages)
                .map_or(&[][..], |range| &state.messages[range])
        };
        let mut wanted = Vec::new();
        // Virtualized UI rows request their own avatars; this covers profiles,
        // calls and the custom emoji in nearby messages.
        for url in pictures_on_screen(state, timeline, false) {
            if !self.requested_pictures.contains(url) {
                self.requested_pictures.insert(url.to_owned());
                self.let_go_emoji.remove(url);
                wanted.push(url.to_owned());
            }
        }
        self.pictured_timeline = self.state.messages.clone();
        // The thread beside is short, and shows its custom emoji whole.
        if let Some(aside) = &self.state.aside {
            if !Arc::ptr_eq(&self.pictured_aside, &aside.messages) {
                for url in pictures_on_screen(state, &aside.messages, false) {
                    if !self.requested_pictures.contains(url) {
                        self.requested_pictures.insert(url.to_owned());
                        self.let_go_emoji.remove(url);
                        wanted.push(url.to_owned());
                    }
                }
                self.pictured_aside = aside.messages.clone();
            }
        } else if !self.pictured_aside.is_empty() {
            self.pictured_aside = Arc::default();
        }
        (!wanted.is_empty()).then_some(Effect::Backend(Command::Discord(DiscordCommand::Pictures(
            wanted,
        ))))
    }

    /// Lets go of the custom emoji pictures in memory, but those the messages
    /// on screen and a short scroll away show, the thread beside and the
    /// topic: the picker that asked for the rest closed, the disk cache keeps
    /// them all, and its next look reads them from there. So an account's
    /// emoji cost memory only while they are looked at. The pictures asked for
    /// are forgotten with them, so a look asks again rather than showing
    /// nothing. One is 16 KB decoded.
    fn unload_emoji_pictures(&mut self) -> Vec<Effect> {
        let (went, called_off) = self.unload_emoji_pictures_but(&HashSet::new());
        if went {
            self.state.picture_changes += 1;
        }
        Self::call_off_pictures(called_off)
    }

    /// The custom emoji pictures the open picker holds that aren't among
    /// `keep`, the ones near what it shows, nor shown elsewhere, let go of
    /// as it scrolls: an account's emoji cost memory only as far as the picker
    /// asks for ahead, however far it scrolled. Nothing on screen changes, so
    /// nothing is laid out again.
    fn keep_emoji_pictures(&mut self, keep: Vec<String>) -> Vec<Effect> {
        let keep: HashSet<String> = keep.into_iter().collect();
        let (_, called_off) = self.unload_emoji_pictures_but(&keep);
        Self::call_off_pictures(called_off)
    }

    /// Fetches custom emoji pictures to disk once per URL this session, at
    /// startup and when the picker opens. Existing cache entries are read by
    /// the fetcher without a network request; a partially populated cache must
    /// not prevent the rest of the account's emoji from being fetched.
    fn cache_emoji_pictures(&mut self) -> Vec<Effect> {
        #[cfg(feature = "discord")]
        {
            if self.emoji_cache_current {
                return Vec::new();
            }
            self.emoji_cache_current = true;
            let urls: Vec<String> = self
                .emoji_sets()
                .into_iter()
                .flat_map(|set| set.emoji)
                .map(|emoji| emoji.picture)
                .filter(|url| !url.is_empty() && self.emoji_prefetched.insert(url.clone()))
                .collect();
            if !urls.is_empty() {
                tracing::info!(pictures = urls.len(), "prefetching custom emoji pictures");
                return vec![Effect::Backend(Command::Discord(
                    DiscordCommand::PrefetchPictures(urls),
                ))];
            }
        }
        Vec::new()
    }

    /// Lets go of the custom emoji pictures but `keep` and those shown
    /// elsewhere; see [`Application::unload_emoji_pictures`]. Says whether
    /// any went, and gives the ones asked for that hadn't come.
    fn unload_emoji_pictures_but(&mut self, keep: &HashSet<String>) -> (bool, Vec<String>) {
        let messages = &self.state.messages;
        let timeline =
            visible_range(messages, &self.visible_messages).map_or(&messages[..], |range| {
                let start = range.start().saturating_sub(PICTURED_AROUND);
                &messages[start..(range.end() + 1 + PICTURED_AROUND).min(messages.len())]
            });
        let aside = self
            .state
            .aside
            .as_ref()
            .map_or(&[][..], |aside| aside.messages.as_slice());
        // The reactions a message's hover bar and menu offer, which draw
        // their pictures too.
        let frequent = self.frequent_reactions(4);
        let frequent: Vec<String> = self
            .emoji_by_id(
                &frequent
                    .iter()
                    .filter_map(|key| key.rsplit_once(':').map(|(_, id)| id))
                    .collect(),
            )
            .into_iter()
            .map(|emoji| emoji.picture)
            .collect();
        let shown: HashSet<&str> = timeline
            .iter()
            .chain(aside)
            .flat_map(|message| &message.emoji)
            .chain(self.state.topic.iter().flat_map(|topic| &topic.emoji))
            .map(|emoji| emoji.picture.as_str())
            .chain(frequent.iter().map(String::as_str))
            .collect();
        let kept = |url: &String| {
            !is_custom_emoji(url) || shown.contains(url.as_str()) || keep.contains(url)
        };
        let before = self.state.pictures.len();
        self.state.pictures.retain(|url, _| kept(url));
        // Those asked for and not come are called off, and not kept if they
        // come all the same: nothing will show them.
        let pictures = &self.state.pictures;
        let called_off: Vec<String> = self
            .requested_pictures
            .iter()
            .filter(|url| !kept(url) && !pictures.contains_key(*url))
            .cloned()
            .collect();
        self.requested_pictures.retain(|url| kept(url));
        self.let_go_emoji.extend(called_off.iter().cloned());
        self.emoji_pictures = self
            .state
            .pictures
            .keys()
            .filter(|url| is_custom_emoji(url))
            .count();
        (self.state.pictures.len() != before, called_off)
    }

    /// Calls off the downloads of `urls`, which nothing will show.
    fn call_off_pictures(urls: Vec<String>) -> Vec<Effect> {
        if urls.is_empty() {
            return Vec::new();
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::CancelPictures(urls),
        ))]
    }

    /// Keeps a picture that arrived, and once more than [`KEPT_PICTURES`]
    /// have, forgets those off screen, which are asked for again when they
    /// show. So that pictures on screen don't make it go through them each
    /// time one arrives, it waits for twice as many as it kept last. Custom
    /// emoji stay: the emoji picker asks for hundreds at once, and they're
    /// small. They don't count towards when the others go, or the emoji of a
    /// few servers would let thousands of avatars pile up.
    fn keep_picture(&mut self, url: String, picture: Arc<Picture>) {
        // A custom emoji the picker let go of before it came shows nowhere.
        if self.let_go_emoji.remove(&url) {
            return;
        }
        let emoji = is_custom_emoji(&url);
        let profile_art =
            chat::is_frame_layer(&url) || (url.contains("/banners/") && url.contains(".gif?"));
        if profile_art && !profile_art_visible(&self.state, &url) {
            self.requested_pictures.remove(&url);
            return;
        }
        if (url.ends_with(chat::EFFECT_PICTURE) || profile_art)
            && !self.effect_pictures.iter().any(|known| known == &url)
        {
            self.effect_pictures.push(url.clone());
        }
        let bytes = picture.rgba.len();
        if url.contains("/banners/") && bytes >= LARGE_BANNER_BYTES {
            self.large_banner_arrivals = self.large_banner_arrivals.saturating_add(bytes);
        }
        match self.state.pictures.insert(url, picture) {
            None => {
                if emoji {
                    self.emoji_pictures += 1;
                } else {
                    self.non_emoji_picture_bytes =
                        self.non_emoji_picture_bytes.saturating_add(bytes);
                }
            }
            Some(previous) => {
                if !emoji {
                    self.non_emoji_picture_bytes = self
                        .non_emoji_picture_bytes
                        .saturating_sub(previous.rgba.len())
                        .saturating_add(bytes);
                }
            }
        }
        self.state.picture_changes += 1;
        let others = self.state.pictures.len() - self.emoji_pictures;
        let count_limit = others > KEPT_PICTURES.max(self.pictures_kept + 64);
        let bytes_limit = self.non_emoji_picture_bytes
            > KEPT_PICTURE_BYTES.max(
                self.pictures_kept_bytes
                    .saturating_add(LARGE_BANNER_TRIM_BYTES),
            );
        let evict_all = count_limit || bytes_limit;
        if !evict_all && self.large_banner_arrivals < LARGE_BANNER_TRIM_BYTES {
            return;
        }
        self.large_banner_arrivals = 0;
        self.trim_offscreen_pictures_inner(evict_all);
    }

    fn non_emoji_picture_bytes(&self) -> usize {
        self.non_emoji_picture_bytes
    }

    pub fn trim_offscreen_pictures(&mut self, force: bool) {
        if !force && self.non_emoji_picture_bytes() <= ROOM_SWITCH_TRIM_BYTES {
            return;
        }
        self.large_banner_arrivals = 0;
        if self.trim_offscreen_pictures_inner(true) {
            self.state.picture_changes += 1;
        }
    }

    fn trim_offscreen_pictures_inner(&mut self, evict_all: bool) -> bool {
        let before = self.state.pictures.len();
        let aside = self
            .state
            .aside
            .as_ref()
            .map(|aside| aside.messages.as_slice());
        // Of a timeline, the rows on screen and those a short scroll away:
        // one that follows a busy channel can hold thousands, each with
        // someone else's avatar. Without a reported viewport yet, cap to the
        // newest window rather than protecting an unbounded history.
        let messages = &self.state.messages;
        let fallback_window = 2 * PICTURED_AROUND + 32;
        let timeline = visible_range(messages, &self.visible_messages).map_or_else(
            || &messages[messages.len().saturating_sub(fallback_window)..],
            |range| {
                let start = range.start().saturating_sub(PICTURED_AROUND);
                &messages[start..(range.end() + 1 + PICTURED_AROUND).min(messages.len())]
            },
        );
        let frequent = self.frequent_reactions(4);
        let frequent_urls: Vec<String> = self
            .emoji_by_id(
                &frequent
                    .iter()
                    .filter_map(|key| key.rsplit_once(':').map(|(_, id)| id))
                    .collect(),
            )
            .into_iter()
            .map(|emoji| emoji.picture)
            .collect();
        let mut shown: HashSet<String> = pictures_on_screen(&self.state, timeline, true)
            .chain(
                aside
                    .into_iter()
                    .flat_map(|aside| pictures_on_screen(&self.state, aside, true)),
            )
            .chain(frequent_urls.iter().map(String::as_str))
            .map(str::to_owned)
            .collect();
        #[cfg(feature = "discord")]
        if self.state.cosmetics.decorations
            && let Some(names) = self.state.discord_names.as_ref()
        {
            let names = names.read();
            let voice_guild = self
                .state
                .voice
                .room
                .as_deref()
                .and_then(discord::parse_room)
                .map(|(guild, _)| guild)
                .filter(|guild| *guild != yapfast_discord::ready::PRIVATE);
            for person in &self.state.voice.participants {
                let raw = if person.local {
                    self.state.account_decoration.clone()
                } else {
                    names.decoration(voice_guild, &person.id)
                };
                if let Some(url) = self.state.cosmetics.decoration(raw.as_deref()) {
                    shown.insert(url.to_owned());
                }
            }
            for room in self.state.scoped_rooms() {
                let guild = discord::parse_room(&room.id)
                    .map(|(guild, _)| guild)
                    .filter(|guild| *guild != yapfast_discord::ready::PRIVATE);
                for person in &room.people {
                    let raw = names.decoration(guild, &person.id);
                    if let Some(url) = self.state.cosmetics.decoration(raw.as_deref()) {
                        shown.insert(url.to_owned());
                    }
                }
            }
        }
        let siblings: Vec<String> = shown
            .iter()
            .filter_map(|url| animated_collectible_sibling(url))
            .collect();
        shown.extend(siblings);
        #[cfg(feature = "discord")]
        {
            let small_copies: Vec<String> = shown
                .iter()
                .filter_map(|url| match yapfast_discord::activity::small_picture(url) {
                    std::borrow::Cow::Owned(small) => Some(small),
                    std::borrow::Cow::Borrowed(_) => None,
                })
                .collect();
            shown.extend(small_copies);
        }
        const MAX_OFFSCREEN_EMOJI: usize = 64;
        const MAX_OFFSCREEN_EMOJI_BYTES: usize = 2 * 1024 * 1024;
        let mut kept_offscreen_emoji = 0usize;
        let mut kept_offscreen_emoji_bytes = 0usize;
        let mut evicted_large = Vec::new();
        self.state.pictures.retain(|url, picture| {
            if shown.contains(url) {
                return true;
            }
            if is_custom_emoji(url) {
                let bytes = picture.rgba.len();
                if kept_offscreen_emoji < MAX_OFFSCREEN_EMOJI
                    && kept_offscreen_emoji_bytes.saturating_add(bytes) <= MAX_OFFSCREEN_EMOJI_BYTES
                {
                    kept_offscreen_emoji += 1;
                    kept_offscreen_emoji_bytes = kept_offscreen_emoji_bytes.saturating_add(bytes);
                    return true;
                }
                return false;
            }
            let large_banner =
                url.contains("/banners/") && picture.rgba.len() >= LARGE_BANNER_BYTES;
            if !evict_all && !large_banner {
                return true;
            }
            if !evict_all {
                evicted_large.push(url.clone());
            }
            false
        });
        if evict_all {
            if self.state.aside.is_none() && !self.pictured_aside.is_empty() {
                self.pictured_aside = Arc::default();
            }
            if self.state.messages.is_empty() && !self.pictured_timeline.is_empty() {
                self.pictured_timeline = Arc::default();
            }
            let pictures = &self.state.pictures;
            self.requested_pictures
                .retain(|url| shown.contains(url) || pictures.contains_key(url));
        } else {
            for url in evicted_large {
                self.requested_pictures.remove(&url);
            }
        }
        if self.state.pictures.capacity() > self.state.pictures.len().saturating_mul(2) + 64 {
            self.state.pictures.shrink_to_fit();
        }
        if self.requested_pictures.capacity() > self.requested_pictures.len().saturating_mul(2) + 64
        {
            self.requested_pictures.shrink_to_fit();
        }
        let (mut emoji_count, mut non_emoji_bytes) = (0usize, 0usize);
        for (url, picture) in &self.state.pictures {
            if is_custom_emoji(url) {
                emoji_count += 1;
            } else {
                non_emoji_bytes = non_emoji_bytes.saturating_add(picture.rgba.len());
            }
        }
        self.emoji_pictures = emoji_count;
        self.non_emoji_picture_bytes = non_emoji_bytes;
        self.pictures_kept = self.state.pictures.len() - self.emoji_pictures;
        self.pictures_kept_bytes = non_emoji_bytes;
        self.state.pictures.len() != before
    }

    fn dispatch_action(&mut self, action: Action) -> Vec<Effect> {
        match action {
            Action::UseButton { item, custom_id } => self.use_button(item, custom_id),
            Action::OpenSelect { item, custom_id } => self.open_select(item, custom_id),
            Action::OpenModalSelect(index) => self.open_modal_select(index),
            Action::ToggleSelect(index) => self.toggle_select(index),
            Action::SearchSelect(query) => self.search_select(query),
            Action::SubmitSelect => self.submit_select(),
            Action::CloseSelect => self.close_select(),
            Action::SetModalField { index, value } => self.set_modal_field(index, value),
            Action::AddModalFiles { index, files } => self.add_modal_files(index, files),
            Action::RemoveModalFile { index, file } => self.remove_modal_file(index, file),
            Action::SubmitModal => self.submit_modal(),
            Action::SlashQuery(_)
            | Action::PickCommand(_)
            | Action::SetCommandOption { .. }
            | Action::RunAppCommand { .. }
            | Action::AskAppCommands
            | Action::FocusCommandOption(_)
            | Action::CloseCommand(_) => self.command_action(action),
            Action::DismissEphemeral(item) => self.dismiss_ephemeral(item),
            Action::CloseModal => {
                // A form being sent stays until Discord answers.
                if self
                    .state
                    .interaction_modal
                    .as_ref()
                    .is_none_or(|modal| modal.nonce.is_none())
                {
                    self.state.interaction_modal = None;
                }
                vec![]
            }
            Action::VisibleMessages {
                room,
                items,
                at_end,
            } if self
                .state
                .aside
                .as_ref()
                .is_some_and(|aside| aside.room == room) =>
            {
                if self.aside_visible == items {
                    return vec![];
                }
                self.aside_visible = items.clone();
                vec![Effect::Backend(Command::VisibleMessages {
                    room,
                    items,
                    at_end,
                })]
            }
            Action::VisibleMessages {
                room,
                items,
                at_end,
            } => {
                if self.state.selected.as_ref() != Some(&room) || self.visible_messages == items {
                    return vec![];
                }
                self.visible_messages = items.clone();
                self.pictured_timeline = Arc::new(Vec::new());
                vec![Effect::Backend(Command::VisibleMessages {
                    room,
                    items,
                    at_end,
                })]
            }
            Action::Navigate(navigation) => self.navigate(navigation),
            Action::OpenDmScreen(screen) => self.open_dm_screen(screen),
            Action::BrowseChannels => self.open_browse(),
            Action::BrowseFollow { room, follow } => self.browse_follow(room, follow),
            Action::MessagePerson(user) => self.message_person(user),
            Action::MessageFromProfile { user, text } => self.message_from_profile(user, text),
            Action::ShowProfilePanel(shown) => {
                self.state.profile_panel = shown;
                self.show_panel_profile()
            }
            Action::Open(id) => self.open(id, false),
            Action::OpenChat(id) => self.open(id, true),
            Action::ShowVoiceChat(chat) => self.show_voice_chat(chat),
            Action::GoToCall => self.go_to_call(),
            Action::OpenAside(id) => self.open_aside(id),
            Action::CloseAside => self.close_aside(),
            Action::ExpandAside => self.expand_aside(),
            Action::AsideEarlier => self.aside_earlier(),
            Action::SetAsideDraft(body) => match self.state.aside.as_ref() {
                Some(aside) => self.set_draft_in(aside.room.clone(), body),
                None => vec![],
            },
            Action::SendAside => self.send_aside(),
            Action::CancelAsideCompose => {
                if let Some(aside) = self.state.aside.as_ref().map(|aside| aside.room.clone()) {
                    self.finish_compose(&aside);
                }
                vec![]
            }
            Action::StageAside(paths) => {
                self.stage_aside(paths);
                vec![]
            }
            Action::UnstageAside(index) => match self.state.aside.as_ref() {
                Some(aside) => self.unstage_in(aside.room.clone(), index),
                None => vec![],
            },
            Action::ToggleAsideSpoiler(index) => match self.state.aside.as_ref() {
                Some(aside) => self.toggle_spoiler_in(aside.room.clone(), index),
                None => vec![],
            },
            Action::SelectRoom(id) => {
                self.manual_unread_room = None;
                self.select_room(id)
            }
            Action::MarkRead(id) => self.mark_read(id),
            Action::ReadAllNotifications => self.mark_all_read(),
            Action::EditLast => self.edit_last(),
            Action::OpenNewDm => self.open_new_dm(),
            Action::NewDmQuery(query) => {
                let Some(new_dm) = &mut self.state.new_dm else {
                    return vec![];
                };
                new_dm.query = query.clone();
                new_dm.error = None;
                vec![Effect::Backend(Command::FindPeople { query })]
            }
            Action::StartDm(contact) => self.start_dm(contact),
            Action::CloseNewDm => {
                self.state.new_dm = None;
                vec![]
            }
            Action::MentionQuery(query) => self.mention_query(query),
            Action::SetDraft(body) => self.set_draft(body),
            Action::Send => {
                self.manual_unread_room = None;
                self.send()
            }
            Action::Reply(item) => self.reply(item),
            Action::Edit(item) => self.edit(item),
            Action::CancelCompose => {
                if let Some(id) = self.state.selected.clone() {
                    self.finish_compose(&id);
                }
                vec![]
            }
            Action::React { item, key } => self.react(item, key),
            Action::RequestDelete(item) => self.request_delete(item),
            Action::DeleteNow(item) => self.delete_now(item),
            Action::Vote { item, answers } => self.vote(item, answers),
            Action::OpenPollDraft => self.open_poll_draft(),
            Action::EditPoll(edit) => self.edit_poll(edit),
            Action::PostPoll => self.post_poll(),
            Action::ClosePollDraft => {
                self.state.poll_draft = None;
                vec![]
            }
            Action::AskEndPoll(item) => self.ask_end_poll(item),
            Action::CancelEndPoll => {
                self.state.confirm_end_poll = None;
                vec![]
            }
            Action::EndPoll => self.end_poll(),
            Action::ShowVoters { item, answer } => self.show_voters(item, answer),
            Action::PinMessage(item) => self.pin_message(item),
            Action::StartForward(item) => self.start_forward(item),
            Action::ChooseForward(target) => self.choose_forward(target),
            Action::SearchForward(query) => self.search_forward(query),
            Action::Forward(note) => self.forward(note),
            Action::CloseForward => {
                self.state.forwarding = None;
                vec![]
            }
            Action::OpenReportMessage { item, aside } => self.open_report_message(item, aside),
            Action::ReportChooseChild(target) => self.report_choose_child(target),
            Action::ReportToggleOption { element, value } => {
                self.report_toggle_option(element, value)
            }
            Action::ReportBack => self.report_back(),
            Action::ReportRetryMenu => self.report_retry_menu(),
            Action::SubmitReport => self.submit_report(),
            Action::CloseReport => self.close_report(),
            Action::ViewEditHistory(item) => {
                self.history_request = self.history_request.wrapping_add(1);
                self.requested_history = None;
                if self.state.message_logger
                    && let Some(room) = self.state.room_of(&item).cloned()
                {
                    self.requested_history = Some((room.clone(), item.clone()));
                    vec![Effect::Backend(Command::Discord(
                        DiscordCommand::EditHistory {
                            request: self.history_request,
                            room: room.clone(),
                            item,
                        },
                    ))]
                } else {
                    vec![]
                }
            }
            Action::CloseEditHistory => {
                self.requested_history = None;
                self.state.edit_history = None;
                vec![]
            }
            Action::ClearMessageLog => {
                self.invalidate_logger(true, Vec::new());
                self.state.edit_history = None;
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::ClearMessageLog,
                ))]
            }
            Action::HideDeletedMessage(item) => {
                if self
                    .state
                    .edit_history
                    .as_ref()
                    .is_some_and(|h| h.item == item)
                {
                    self.state.edit_history = None;
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::HideDeletedMessage(item),
                ))]
            }
            Action::HideAllDeletedMessages => {
                self.state.edit_history = None;
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::HideAllDeletedMessages,
                ))]
            }
            Action::SetMessageLogger(enabled) => {
                if !enabled {
                    self.invalidate_logger(true, Vec::new());
                }
                self.state.message_logger = enabled;
                if !enabled {
                    self.state.edit_history = None;
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SetMessageLogger(enabled),
                ))]
            }
            Action::SetTranslatorPlugin(enabled) => {
                self.set_translator_plugin(enabled);
                vec![]
            }
            Action::SetChatExportPlugin(enabled) => self.set_chat_export_plugin(enabled),
            Action::SetExportIncludeLogger(include) => {
                if !include {
                    self.cancel_private_export();
                }
                self.state.export_include_logger = include;
                vec![]
            }
            Action::TranslateMessage(item) => self.translate_message(item, None, None, false),
            Action::HideTranslation(item) => {
                self.hide_translation(&item);
                vec![]
            }
            Action::SetTranslateTargetLang(code) => {
                self.set_translate_target_lang(code);
                vec![]
            }
            Action::SetAutoTranslationConsent(allowed) => {
                self.set_translation_consent(allowed);
                vec![]
            }
            Action::SetAutoTranslateRooms(rooms) => {
                self.set_auto_translate_rooms(rooms);
                vec![]
            }
            Action::ToggleAutoTranslateRoom(room) => self.toggle_auto_translate_room(room),
            Action::TranslationReady {
                request_id,
                room,
                item,
                target_lang,
                result,
            } => self.translation_ready(request_id, room, item, target_lang, result),
            Action::ExportChat(room) => self.export_chat(room),
            Action::ToggleSwitcher => self.toggle_switcher(),
            Action::SearchSwitcher(query) => {
                if let Some(switcher) = &mut self.state.switcher {
                    *switcher = query;
                }
                vec![]
            }
            Action::SwitchTo(id) => self.switch_to(id),
            Action::CloseSwitcher => {
                self.state.switcher = None;
                vec![]
            }
            Action::CancelDelete => {
                self.state.confirm_delete = None;
                vec![]
            }
            Action::ConfirmDelete => self.confirm_delete(),
            Action::Retry(item) if item.starts_with("c:") => self.retry_command(&item),
            Action::Retry(item) => {
                self.queue_action(item, |room, item| Command::Retry { room, item })
            }
            Action::CancelSend(item) if item.starts_with("c:") => {
                self.cancel_command(&item);
                vec![]
            }
            Action::CancelSend(item) => {
                if !self
                    .state
                    .message(&item)
                    .is_some_and(|message| message.can_cancel_send())
                {
                    return vec![];
                }
                if let Some(selected) = self.state.selected.as_deref()
                    && self
                        .state
                        .composer_error
                        .as_ref()
                        .is_some_and(|(room, _)| room == selected)
                {
                    self.state.composer_error = None;
                }
                self.queue_action(item, |room, item| Command::Cancel { room, item })
            }
            Action::Stage(paths) => {
                self.stage(paths);
                vec![]
            }
            Action::Unstage(index) => self.unstage(index),
            Action::ToggleSpoiler(index) => self.toggle_spoiler(index),
            Action::SaveAttachment {
                item,
                index,
                path,
                fallback,
            } => self.save_attachment(item, index, path, fallback),
            Action::CopyAttachment { item, index } => self.copy_attachment(item, index),
            Action::ViewImage { item, index } => self.view_image(None, item, index),
            Action::ViewImageInRoom { room, item, index } => {
                self.view_image(Some(room), item, index)
            }
            Action::ViewProfileAvatar => self.view_profile_avatar(),
            Action::PlayVideo {
                item,
                index,
                width,
                height,
            } => self.play_video(item, index, (width, height)),
            Action::Video(command) => {
                if command == chat::VideoCommand::Stop {
                    self.state.video = None;
                }
                vec![Effect::Backend(Command::Video(command))]
            }
            Action::StepImage(step) => self.step_image(step),
            Action::CloseImage => {
                self.state.viewer = None;
                vec![]
            }
            Action::DismissNotice => {
                self.state.notice = None;
                vec![]
            }
            Action::DismissComposerError => {
                self.state.composer_error = None;
                vec![]
            }
            Action::DismissAccountRestriction => {
                self.state.account_restriction_dismissed = true;
                vec![]
            }
            Action::Jump(item) => self.jump(item, false),
            Action::JumpInRoom { room, item } => self.jump_in_room(room, item),
            Action::JumpToUnread => match self.state.first_unread.clone() {
                Some(item) => self.jump(item, true),
                None => vec![],
            },
            Action::Reading(reading) => {
                self.state.reading = reading;
                self.read_latest()
            }
            Action::Later => self.later(),
            Action::JumpToPresent => self.jump_to_present(),
            Action::LoadPictures(urls) => self.load_pictures(urls),
            Action::LoadPicturesFirst(urls) => self.load_pictures_first(urls),
            Action::UnloadEmojiPictures => self.unload_emoji_pictures(),
            Action::KeepEmojiPictures(keep) => self.keep_emoji_pictures(keep),
            Action::CacheEmojiPictures => self.cache_emoji_pictures(),
            Action::Earlier => self.earlier(),
            Action::Login {
                homeserver,
                username,
                password,
            } => self.login(homeserver, username, password),
            Action::Restore => {
                if self.state.busy || self.state.account.is_some() || self.state.preview {
                    vec![]
                } else {
                    self.start(chat::Start::Restore)
                }
            }
            Action::Recover(key) => self.recover(key),
            Action::RefreshTrust => {
                if self.state.busy || self.state.preview || self.state.account.is_none() {
                    return vec![];
                }
                self.state.busy = true;
                vec![Effect::Backend(Command::RefreshTrust)]
            }
            Action::RetrySync => {
                if self.state.busy || self.state.preview || self.state.account.is_none() {
                    vec![]
                } else {
                    vec![Effect::Backend(Command::RetrySync)]
                }
            }
            Action::Logout => self.logout(),
            Action::Preview => self.start_preview(),
            Action::RequestJoinVoice(id) => self.request_join_voice(id),
            Action::StartVideoCall(id) => self.request_video_call(id),
            Action::NavigateBack => self.walk_history(true),
            Action::NavigateForward => self.walk_history(false),
            Action::AcceptCall(id) => self.accept_call(id),
            Action::SilenceCall(room) => {
                let message_id = self.state.call_message_ids.get(&room).cloned();
                self.state.silenced_calls.insert(room, message_id);
                vec![]
            }
            Action::DeclineCall(room) => {
                self.state.silenced_calls.remove(&room);
                if let Some(choice) = self.state.call_members.get_mut(&room) {
                    *choice = None;
                }
                if self.state.switch_voice.as_deref() == Some(room.as_str()) {
                    self.state.switch_voice = None;
                }
                if self.state.pending_camera.as_deref() == Some(room.as_str()) {
                    self.state.pending_camera = None;
                }
                if self
                    .state
                    .pending_watch
                    .as_ref()
                    .is_some_and(|(pending_room, _)| pending_room == &room)
                {
                    self.state.pending_watch = None;
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::DeclineCall { room },
                ))]
            }
            Action::Befriend(user) => match self.state.relation(&user) {
                Relation::Stranger | Relation::Incoming => {
                    vec![Effect::Backend(Command::Discord(DiscordCommand::Friend {
                        user,
                        add: true,
                    }))]
                }
                _ => vec![],
            },
            Action::RemoveFriendRequest(user) => match self.state.relation(&user) {
                Relation::Incoming | Relation::Outgoing => {
                    vec![Effect::Backend(Command::Discord(DiscordCommand::Friend {
                        user,
                        add: false,
                    }))]
                }
                _ => vec![],
            },
            Action::Pin { room, pinned } => self.pin(room, pinned),
            Action::SetPinned(pinned) => {
                self.state.pinned = pinned;
                vec![]
            }
            Action::CloseDm(room) => self.close_dm(room),
            Action::ShowPins(shown) => self.show_pins(shown),
            Action::HoverReaction(hovered) => self.hover_reaction(hovered),
            Action::OpenGifs => self.open_gifs(),
            Action::OpenStickers => self.open_stickers(),
            Action::CloseStickers => self.close_stickers(),
            Action::StickersShown(shown) => self.stickers_shown(shown),
            Action::SearchStickers(query) => self.search_stickers(query),
            Action::PickSticker(id) => self.pick_sticker(id),
            Action::FavoriteSticker(id) => self.favorite_sticker(id),
            Action::FavoriteEmoji(key) => self.favorite_emoji(key),
            Action::WantedPictures(urls) => self.wanted_pictures(urls),
            Action::CloseGifs => self.close_gifs(),
            Action::SearchGifs(query) => self.search_gifs(query),
            Action::ShowGifs(view) => self.show_gifs(view),
            Action::SearchGifCategory(name) => self.search_gif_category(name),
            Action::GifsShown { shown, near_end } => self.gifs_shown(shown, near_end),
            Action::PickGif { url, insert } => self.pick_gif(url, insert),
            Action::FavoriteGif(url) => self.favorite_gif(url),
            Action::FavoriteMessageGif { item, index } => self.favorite_message_gif(item, index),
            Action::LoadFavoriteGifs => self.load_favorite_gifs(),
            Action::ShowReactions { item, key } => self.show_reactions(item, key),
            Action::CloseReactions => self.close_reactions(),
            Action::ShowReactors(key) => self.show_reactors(key),
            Action::MoreReactors => self.more_reactors(),
            Action::RemoveReactor(user) => self.remove_reactor(user),
            Action::ShowThreads(shown) => self.show_threads(shown),
            Action::SearchThreads(query) => self.search_threads(query),
            Action::MoreThreads => self.more_threads(),
            Action::SearchPosts(query) => self.search_posts(query),
            Action::MorePosts => self.more_posts(),
            Action::ToggleForumTag(tag) => self.toggle_forum_tag(tag),
            Action::SetForumSort(by_creation) => self.set_forum_sort(by_creation),
            Action::SetForumGallery(gallery) => self.set_forum_gallery(gallery),
            Action::NewPost => {
                self.open_new_post();
                vec![]
            }
            Action::WriteNewPost { title, body } => {
                self.write_new_post(title, body);
                vec![]
            }
            Action::TogglePostTag(tag) => {
                self.toggle_post_tag(tag);
                vec![]
            }
            Action::CreatePost => self.create_post(),
            Action::CloseNewPost => {
                self.close_new_post(false);
                vec![]
            }
            Action::LeaveNewPost => {
                self.close_new_post(true);
                vec![]
            }
            Action::StayInNewPost => {
                if let Some(post) = &mut self.state.new_post {
                    post.leaving = false;
                }
                vec![]
            }
            Action::NewThread { message, from } => self.open_new_thread(message, from),
            Action::WriteNewThread { name, body } => {
                self.write_new_thread(name, body);
                vec![]
            }
            Action::SetThreadPrivate(private) => {
                self.set_thread_private(private);
                vec![]
            }
            Action::CreateThread => self.create_thread(),
            Action::CloseNewThread => {
                self.close_new_thread(false);
                vec![]
            }
            Action::LeaveNewThread => {
                self.close_new_thread(true);
                vec![]
            }
            Action::StayInNewThread => {
                if let Some(form) = &mut self.state.new_thread {
                    form.leaving = false;
                }
                vec![]
            }
            Action::Search(query) => self.search(query, vec![]),
            Action::SearchWithBindings { query, bindings } => self.search(query, bindings),
            Action::SearchHere => self.search_here(),
            Action::CloseSearch => self.close_search(),
            Action::SearchFilterMembers(query) => self.request_server_members(&query),
            Action::SearchViewport { start, end } => self.search_viewport(start, end),
            Action::MembersViewport { start, end } => self.members_viewport(start, end),
            Action::MoreResults => self.more_results(),
            Action::SearchPage(page) => self.search_page(page),
            Action::SearchStartAt(position) => self.search_start_at(position),
            Action::SearchJumpResult(position) => self.search_jump_result(position),
            Action::SetVoiceChannelStatus { room, status } => {
                let normalized = status.and_then(|text| {
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                });
                match &normalized {
                    Some(text) => {
                        self.state.voice_statuses.insert(room.clone(), text.clone());
                    }
                    None => {
                        self.state.voice_statuses.remove(&room);
                    }
                }
                if self.state.preview {
                    return vec![];
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SetVoiceChannelStatus {
                        room,
                        status: normalized,
                    },
                ))]
            }
            Action::SendVoiceMessage {
                room,
                expected_account,
                expected_generation,
                ogg,
                duration_secs,
                waveform,
            } => {
                if self.state.preview || Network::of(&room) != Network::Discord {
                    return vec![];
                }
                if !self.state.discord_linked || self.state.switching_account {
                    return vec![];
                }
                if expected_generation
                    .is_some_and(|generation| generation != self.discord_generation())
                {
                    return vec![];
                }
                if expected_account.is_some() && expected_account != self.state.discord_user {
                    return vec![];
                }
                let Some(dest) = self.state.rooms.iter().find(|listed| listed.id == room) else {
                    self.state.notice = Some(
                        crate::clock::tr(
                            "Could not send voice message: the channel is no longer available.",
                            "Не удалось отправить голосовое сообщение: канал больше недоступен.",
                        )
                        .into(),
                    );
                    return vec![];
                };
                if !self.state.writable(dest) {
                    self.state.notice = Some(
                        crate::clock::tr(
                            "Could not send voice message: you can no longer write in this channel.",
                            "Не удалось отправить голосовое сообщение: у вас больше нет прав писать в этот канал.",
                        )
                        .into(),
                    );
                    return vec![];
                }
                self.manual_unread_room = None;
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SendVoiceMessage {
                        room,
                        ogg,
                        duration_secs,
                        waveform,
                    },
                ))]
            }
            Action::MarkUnread { room, message } => {
                if self.state.preview || Network::of(&room) != Network::Discord {
                    return vec![];
                }
                let before_message = self
                    .state
                    .messages
                    .iter()
                    .position(|item| item.id == message)
                    .and_then(|pos| pos.checked_sub(1))
                    .and_then(|prev| self.state.messages.get(prev))
                    .map(|prev| prev.id.clone())
                    .or_else(|| {
                        message
                            .parse::<u64>()
                            .ok()
                            .map(|id| id.saturating_sub(1).to_string())
                    });
                let Some(before_message) = before_message else {
                    return vec![];
                };
                self.manual_unread_room = Some(room.clone());
                if self.state.selected.as_deref() == Some(room.as_str()) {
                    self.state.first_unread = Some(message);
                    self.state.unread_jump = self.state.unread_jump.wrapping_add(1);
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::MarkUnread {
                        room,
                        before_message,
                        sync: self.state.sync_discord_reads,
                    },
                ))]
            }
            Action::ResolveMessageInvites(codes) => {
                if self.state.preview || self.state.discord_user.is_none() {
                    return vec![];
                }
                let mut effects = Vec::new();
                for code in codes.into_iter().take(4) {
                    if self.state.invite_cards.contains_key(&code) {
                        continue;
                    }
                    if self.state.invite_cards.len() >= 128 {
                        self.state.invite_cards.clear();
                    }
                    self.state
                        .invite_cards
                        .insert(code.clone(), InviteCardState::Loading);
                    effects.push(Effect::Backend(Command::Discord(
                        DiscordCommand::ResolveMessageInvite { code },
                    )));
                }
                effects
            }
            Action::JoinInviteCard(code) => {
                if let Some(InviteCardState::Ready(preview)) = self.state.invite_cards.get(&code)
                    && self
                        .state
                        .servers
                        .iter()
                        .any(|server| server.id == preview.server)
                {
                    let preview = (**preview).clone();
                    return self.open_joined(&preview.server, preview.room, preview.voice);
                }
                self.open_invite_link(code)
            }
            Action::PeekChannel(room) => self.peek_channel(room),
            Action::ClosePeek => self.close_peek(),
            Action::FetchStreamPreview {
                room,
                user,
                version,
            } => self.fetch_stream_preview(room, user, version),
            Action::ClearStreamPreview => self.clear_stream_preview(),
            Action::OpenAddPeople => self.open_add_people(),
            Action::AddPeopleQuery(query) => {
                if let Some(picker) = &mut self.state.add_people {
                    picker.query = query;
                }
                vec![]
            }
            Action::ChoosePerson(user) => self.choose_person(user),
            Action::AddPeople => self.add_people(),
            Action::CloseAddPeople => {
                self.state.add_people = None;
                vec![]
            }
            Action::MuteDm { room, muting } => self.mute_dm(room, muting),
            Action::ChangeNotifications { place, change } => {
                self.change_notifications(place, change)
            }
            Action::PinChannel { room, pinned } => self.pin_channel(room, pinned),
            Action::MoveChannel { room, landing } => self.move_channel(room, landing),
            Action::AnswerMoveSync(sync) => self.answer_move_sync(sync),
            Action::FollowChannel { room, follow } => self.follow_channel(room, follow),
            Action::ShowAllChannels { server, show } => self.show_all_channels(server, show),
            Action::JoinThread {
                room,
                join,
                location,
            } => self.join_thread(room, join, location),
            Action::OpenInvite(place) => self.open_invite(place),
            Action::MakeInvite { max_age, max_uses } => self.make_invite(max_age, max_uses),
            Action::CloseInvite => {
                self.state.invite = None;
                vec![]
            }
            Action::InviteToServer { user, server } => self.invite_to_server(user, server),
            Action::OpenJoinServer => self.open_join(),
            Action::FindInvite(typed) => self.find_invite(typed),
            Action::OpenInviteLink(code) => self.open_invite_link(code),
            Action::JoinServer => self.join_server(),
            Action::OpenJoinCaptcha => self.open_join_captcha(),
            Action::CloseJoin => {
                self.state.join = None;
                vec![]
            }
            Action::OpenVerificationForm(server) => self.open_verification_form(server),
            Action::ReloadVerificationForm => self.reload_verification_form(),
            Action::SetVerificationTerms { index, agreed } => {
                self.set_verification_terms(index, agreed)
            }
            Action::SetVerificationText { index, text } => self.set_verification_text(index, text),
            Action::SetVerificationChoice { index, choice } => {
                self.set_verification_choice(index, choice)
            }
            Action::SubmitVerificationForm => self.submit_verification_form(),
            Action::OpenVerificationInBrowser => self.open_verification_in_browser(),
            Action::CloseVerificationForm => {
                self.state.verification = None;
                vec![]
            }
            Action::OpenEventLink { guild, event } => self.open_event_link(guild, event),
            Action::ToggleEventInterest => self.toggle_event_interest(),
            Action::CloseEvent => {
                self.state.scheduled_event = None;
                vec![]
            }
            Action::OpenGiftLink(code) => self.open_gift_link(code),
            Action::RedeemGift => self.redeem_gift(),
            Action::OpenGiftInBrowser => self.open_gift_in_browser(),
            Action::CloseGift => {
                self.state.gift = None;
                vec![]
            }
            Action::OpenOAuthLink(query) => self.open_oauth_link(query),
            Action::ChooseOAuthGuild(guild) => self.choose_oauth_guild(guild),
            Action::AuthorizeOAuth => self.authorize_oauth(),
            Action::CloseOAuth => {
                self.state.oauth = None;
                vec![]
            }
            Action::NewChannel { place, kind } => self.new_channel(place, kind),
            Action::AskChannel(ask) => self.ask_channel(ask),
            Action::OpenChannelSettings(room) => self.open_channel_settings(room),
            Action::ChannelSettings(input) => self.channel_input(input),
            Action::SaveChannel { kind, settings } => self.save_channel(kind, settings),
            Action::CloseChannelDialog => {
                self.state.channel_dialog = None;
                vec![]
            }
            Action::AskLeaveServer(server) => self.ask_leave(server),
            Action::AskLeaveGroup(room) => self.ask_leave_group(room),
            Action::ToggleSilentLeave => {
                if let Some(dialog) = self
                    .state
                    .leave
                    .as_mut()
                    .filter(|dialog| dialog.group && !dialog.leaving)
                {
                    dialog.silent = !dialog.silent;
                }
                vec![]
            }
            Action::Leave => self.leave(),
            Action::CloseLeave => {
                self.state.leave = None;
                vec![]
            }
            Action::EditProfile => self.edit_profile(),
            Action::EditServerProfile(place) => self.edit_server_profile(place),
            Action::WriteProfile { field, text } => {
                self.write_profile(field, text);
                vec![]
            }
            Action::PickProfilePicture { kind, path } => self.pick_profile_picture(kind, path),
            Action::ResetProfilePicture(kind) => {
                self.reset_profile_picture(kind);
                vec![]
            }
            Action::UndoProfileEdits => {
                self.undo_profile_edits();
                vec![]
            }
            Action::SaveProfile => self.save_profile(),
            #[cfg(feature = "discord")]
            Action::AccountSettings(action) => self.account_settings_action(action),
            Action::UnlockNitro => self.unlock_nitro(),
            Action::CloseProfileEditor => {
                self.state.profile_editor = None;
                vec![]
            }
            Action::OpenServerSettings(place) => self.open_server_settings(place),
            Action::ServerSettingsSection(section) => self.server_settings_section(section),
            Action::WriteServerSetting { field, text } => {
                self.write_server_setting(field, text);
                vec![]
            }
            Action::ToggleServerSetting(toggle) => {
                self.toggle_server_setting(toggle);
                vec![]
            }
            Action::ChooseServerSetting(choice) => self.choose_server_setting(choice),
            Action::PickServerPicture { kind, path } => self.pick_server_picture(kind, path),
            Action::RemoveServerPicture(kind) => {
                self.remove_server_picture(kind);
                vec![]
            }
            Action::UndoServerSettings => {
                self.undo_server_settings();
                vec![]
            }
            Action::SaveServerSettings => self.save_server_settings(),
            Action::Roles(input) => self.role_input(input),
            Action::Emoji(input) => self.emoji_input(input),
            Action::Stickers(input) => self.sticker_input(input),
            Action::Members(input) => self.member_input(input),
            Action::Ownership(input) => self.ownership_input(input),
            Action::Invites(input) => self.invite_input(input),
            Action::Bans(input) => self.ban_input(input),
            Action::AuditLog(input) => self.audit_log_input(input),
            Action::CloseServerSettings => {
                self.close_server_settings();
                vec![]
            }
            Action::ChooseMfa(method) => self.choose_mfa(method),
            Action::WriteMfa(code) => {
                self.write_mfa(code);
                vec![]
            }
            Action::ResendMfa => self.resend_mfa(),
            Action::ConfirmMfa => self.confirm_mfa(),
            Action::CancelMfa => self.cancel_mfa(),
            Action::ChangeRelationship { user, change } => self.change_relationship(user, change),
            Action::AskPerson { user, ask } => self.ask_person(user, ask),
            Action::AnswerPerson(text) => self.answer_person(text),
            Action::ClosePersonDialog => {
                self.state.person_dialog = None;
                vec![]
            }
            Action::MentionPerson(user) => self.mention_person(user),
            Action::CallPerson(user) => self.call_person(user),
            Action::SaveNote { user, note } => self.save_note(user, note),
            Action::AskMember { place, user, ask } => self.ask_member(place, user, ask),
            Action::ChoosePersonOption(choice) => {
                if let Some(dialog) = &mut self.state.person_dialog {
                    dialog.choice = choice;
                }
                vec![]
            }
            Action::ChangeMember {
                place,
                user,
                change,
            } => self.change_member(place, user, change),
            Action::LinkDiscord => {
                if self.state.preview
                    || (self.state.discord_linked && !self.state.manage_accounts_adding)
                    || !cfg!(feature = "discord")
                {
                    return vec![];
                }
                self.state.discord_link = Some(DiscordLink::Starting);
                vec![Effect::LinkDiscord]
            }
            Action::LinkDiscordToken(token) => {
                if self.state.preview
                    || (self.state.discord_linked && !self.state.manage_accounts_adding)
                    || !cfg!(feature = "discord")
                {
                    return vec![];
                }
                if token.trim().is_empty() {
                    return vec![];
                }
                self.state.discord_link = Some(DiscordLink::Checking);
                vec![Effect::LinkDiscordToken(token)]
            }
            Action::OpenDiscordCaptcha => match &self.state.discord_link {
                Some(DiscordLink::Captcha(page)) => vec![Effect::OpenPage(page.clone())],
                _ => vec![],
            },
            Action::CancelDiscordLink => match self.state.discord_link.take() {
                Some(_) => vec![Effect::StopDiscordLink],
                None => vec![],
            },
            Action::OpenManageAccounts => self.open_manage_accounts(),
            Action::CloseManageAccounts => self.close_manage_accounts(),
            Action::StartAddAccount => self.start_add_account(),
            Action::CancelAddAccount => self.cancel_add_account(),
            Action::SwitchDiscordAccount(user_id) => self.switch_discord_account(user_id),
            Action::LogoutDiscordAccount(user_id) => self.logout_discord_account(user_id),
            Action::StepChannel(delta) => self.step_channel(delta),
            Action::StepServer(delta) => self.step_server(delta),
            Action::UnlinkDiscord => {
                if self.state.discord_linked && self.state.account.is_some() {
                    vec![Effect::Backend(Command::Discord(DiscordCommand::Unlink))]
                } else {
                    vec![]
                }
            }
            Action::OpenAddFriend => {
                if self.state.discord_user.is_some() {
                    self.state.add_friend = Some(AddFriend::default());
                }
                vec![]
            }
            Action::AddFriend(username) => self.add_friend(username),
            Action::CloseAddFriend => {
                self.state.add_friend = None;
                vec![]
            }
            Action::OpenStatusEditor => {
                if self.state.discord_user.is_some() {
                    self.state.status_editor = Some(StatusEditor::default());
                }
                vec![]
            }
            Action::SetCustomStatus {
                emoji,
                text,
                clear_after,
            } => self.set_custom_status(emoji, text, clear_after),
            Action::ClearCustomStatus => self.save_status(None),
            Action::CloseStatusEditor => {
                self.state.status_editor = None;
                vec![]
            }
            Action::SetStatus(status) => {
                if self.state.preview
                    || self.state.discord_user.is_none()
                    || self.state.discord_presence.as_ref() == Some(&status)
                {
                    return vec![];
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SetStatus(status),
                ))]
            }
            Action::ShowGame(shown) => {
                if self.state.preview
                    || self.state.discord_user.is_none()
                    || self.state.discord_show_game == shown
                {
                    return vec![];
                }
                // The switch moves at once; a refusal moves it back.
                self.state.discord_show_game = shown;
                if !shown {
                    self.state.discord_playing = None;
                    #[cfg(feature = "discord")]
                    {
                        self.state.discord_presence_preview = Default::default();
                    }
                }
                vec![Effect::Backend(Command::Discord(DiscordCommand::ShowGame(
                    shown,
                )))]
            }
            Action::SoundboardVolume(slider) => {
                // Discord keeps the volume on its slider's curve.
                let volume = crate::volume::from_slider(slider.clamp(0.0, 100.0)) * 100.0;
                if self.state.preview
                    || self.state.discord_user.is_none()
                    || (self.state.soundboard_volume - volume).abs() < 0.01
                {
                    return vec![];
                }
                self.state.soundboard_volume = volume;
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SoundboardVolume(volume),
                ))]
            }
            Action::LoadSoundCatalog => {
                if self.state.preview || self.state.discord_user.is_none() {
                    return vec![];
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SoundCatalog,
                ))]
            }
            Action::SetJoinSound { server, sound } => {
                if self.state.preview || self.state.discord_user.is_none() {
                    return vec![];
                }
                // The sound's own server, from the sounds Settings offered.
                let sound = match sound {
                    None => None,
                    Some(id) => {
                        let found = self
                            .state
                            .sound_catalog
                            .iter()
                            .flat_map(|groups| groups.iter())
                            .flat_map(|group| &group.sounds)
                            .find(|sound| sound.id == id);
                        let Some(found) = found else { return vec![] };
                        Some((id, found.guild.clone()))
                    }
                };
                // Shown at once; the settings Discord sends back confirm it.
                self.state.join_sounds.retain(|join| join.server != server);
                if let Some((id, guild)) = &sound {
                    self.state.join_sounds.push(JoinSound {
                        server: server.clone(),
                        sound: id.clone(),
                        guild: guild.clone(),
                    });
                }
                vec![Effect::Backend(Command::Discord(
                    DiscordCommand::SetJoinSound { server, sound },
                ))]
            }
            Action::Inactive { since, show_idle } => {
                // Discord keeps it through reconnecting, so it goes even
                // before Discord connects. On the sign-in screen nothing
                // runs to hear it.
                let signed_out = self.state.account.is_none() && !self.state.busy;
                if self.state.preview || signed_out {
                    return vec![];
                }
                let mut effects = self.feed_quiet_since(since);
                effects.push(Effect::Backend(Command::Discord(
                    DiscordCommand::Inactive { since, show_idle },
                )));
                effects
            }
            Action::ConfirmVoiceSwitch => self.confirm_voice_switch(),
            Action::CancelVoiceSwitch => {
                self.state.switch_voice = None;
                self.state.pending_watch = None;
                self.state.pending_camera = None;
                vec![]
            }
            Action::WatchCallStream { room, user } => self.request_watch_call_stream(room, user),
            Action::ShowVoicePerson { room, user } => self.show_voice_person(room, user),
            Action::DismissVoiceError => {
                self.state.voice.error = None;
                vec![]
            }
            Action::ReplyPing(ping) => {
                self.state.reply_ping = ping;
                vec![]
            }
            Action::ToggleReplyPing { aside } => {
                let room = if aside {
                    self.state.aside.as_ref().map(|aside| &aside.room)
                } else {
                    self.state.selected.as_ref()
                };
                if let Some(room) = room.cloned()
                    && let Some(Compose::Reply { ping, .. }) = self.state.compose.get_mut(&room)
                {
                    *ping = !*ping;
                }
                vec![]
            }
            Action::StripTracking(strip) => {
                self.state.strip_tracking = strip;
                vec![]
            }
            Action::HideNameplates(hide) => {
                self.state.hide_nameplates = hide;
                vec![]
            }
            Action::OpenProfileTab(tab) => self.open_profile_tab(tab),
            Action::LoadOwnProfile => self.load_own_profile(),
            Action::OpenWishlist => self.open_wishlist(),
            Action::ChooseServerTag(server) => {
                self.choose_server_tag(server);
                vec![]
            }
            Action::ChooseNameStyle {
                font,
                effect,
                colours,
            } => {
                self.choose_name_style(font, effect, &colours);
                vec![]
            }
            Action::SetCosmetics(cosmetics) => {
                self.state.cosmetics = cosmetics;
                vec![]
            }
            Action::WindowFocused(focused) => self.window_focused(focused),
            Action::ActivityCardsHidden(hidden) => self.set_activity_cards_hidden(hidden),
            Action::SkipCallPrompt(skip) => {
                self.state.skip_call_prompt = skip;
                vec![]
            }
            Action::HideBlocked(hide) => {
                if self.state.hide_blocked == hide && !(hide && self.state.show_blocked) {
                    return vec![];
                }
                self.state.hide_blocked = hide;
                if hide {
                    self.state.show_blocked = false;
                }
                self.reapply_blocked_filter();
                vec![]
            }
            Action::ShowBlocked(show) => {
                if self.state.show_blocked == show && !(show && self.state.hide_blocked) {
                    return vec![];
                }
                self.state.show_blocked = show;
                if show {
                    self.state.hide_blocked = false;
                }
                self.reapply_blocked_filter();
                vec![]
            }
            Action::ShowHiddenChannels(shown) => {
                if self.state.show_hidden_channels == shown {
                    return vec![];
                }
                self.state.show_hidden_channels = shown;
                self.list_discord()
            }
            Action::SyncDiscordReads(sync) => {
                self.state.sync_discord_reads = sync;
                vec![]
            }
            Action::ShowProfile { user, large } => self.show_profile(user, large),
            Action::ShowDmProfile(id) => self.show_dm_profile(id),
            Action::PreviewServer(server) => self.preview_server(server),
            Action::ShowFriendProfile { user, large } => self.show_friend_profile(user, large),
            Action::EnlargeProfile => {
                if let Some(view) = &mut self.state.profile {
                    view.large = true;
                }
                vec![]
            }
            Action::CloseProfile => {
                self.state.profile = None;
                self.trim_offscreen_pictures(false);
                vec![]
            }
            Action::ShowRole(role) => self.show_role(role),
            Action::CloseRole => {
                self.state.role = None;
                vec![]
            }
            Action::AnswerRequest(accept) => self.answer_request(accept),
            Action::Voice(voice::Command::Join(id)) => self.dispatch(Action::RequestJoinVoice(id)),
            Action::Voice(command) => self.voice_command(command),
            Action::UnmuteOnJoin => self.voice_command_quietly(voice::Command::Mute(false)),
            Action::DeafenOnJoin => self.voice_command_quietly(voice::Command::Deafen(true)),
            Action::DeafenOnJoinRemember { muted_before } => {
                self.voice_command_quietly(voice::Command::DeafenOnJoin { muted_before })
            }
            Action::SetFakeDeafenPlugin(on) => self.set_fake_deafen_plugin(on),
            Action::ToggleFakeDeafen => self.toggle_fake_deafen(),
        }
    }

    fn reapply_blocked_filter(&mut self) {
        let all = match self.with_blocked.take() {
            Some((all, shown)) if Arc::ptr_eq(&shown, &self.state.messages) => all,
            _ => self.state.messages.clone(),
        };
        self.state.messages = self.without_blocked(all);
        if let Some(aside) = self.state.aside.as_mut() {
            let all = match self.aside_with_blocked.take() {
                Some((all, shown)) if Arc::ptr_eq(&shown, &aside.messages) => all,
                _ => aside.messages.clone(),
            };
            let shown = if self.state.hide_blocked && all.iter().any(|message| message.blocked) {
                let filtered: TimelineArc = Arc::new(
                    all.iter()
                        .filter(|message| !message.blocked)
                        .cloned()
                        .collect(),
                );
                self.aside_with_blocked = Some((all, filtered.clone()));
                filtered
            } else {
                all
            };
            aside.messages = shown;
        } else {
            self.aside_with_blocked = None;
        }
    }

    /// `messages` as the timeline shows them: without those from people
    /// this account blocked when they're hidden. The whole timeline is kept
    /// aside then, sharing its messages, to show them again.
    fn without_blocked(&mut self, messages: TimelineArc) -> TimelineArc {
        if !self.state.hide_blocked || !messages.iter().any(|message| message.blocked) {
            self.with_blocked = None;
            return messages;
        }
        let shown: TimelineArc = Arc::new(
            messages
                .iter()
                .filter(|message| !message.blocked)
                .cloned()
                .collect(),
        );
        self.with_blocked = Some((messages, shown.clone()));
        shown
    }

    /// A notification titled with who wrote where: the person alone in a DM, else with
    /// the group, the Matrix room, or the Discord channel and its server.
    fn alert(&self, notification: chat::Notification) -> chat::Alert {
        let chat::Notification {
            room,
            author,
            body,
            avatar,
            mention,
        } = notification;
        let place = self.state.rooms.iter().find(|known| known.id == room);
        let server = self
            .state
            .servers
            .iter()
            .find(|server| server.channels.contains(&room));
        let title = match (place, server) {
            (Some(place), _) if place.direct && place.person.is_some() => author,
            (Some(place), Some(server)) if server.discord => {
                format!("{author} in #{} ({})", place.name, server.name)
            }
            (Some(place), _) => format!("{author} in {}", place.name),
            (None, _) => author,
        };
        let picture = avatar.and_then(|avatar| self.state.pictures.get(&avatar).cloned());
        chat::Alert {
            room,
            title,
            body,
            picture,
            call: false,
            mention,
        }
    }

    fn invalidate_logger(&mut self, all: bool, items: Vec<(String, bool)>) {
        let removed: HashMap<_, _> = items.into_iter().collect();
        if all
            || self
                .requested_history
                .as_ref()
                .is_some_and(|(_, item)| removed.contains_key(item))
        {
            self.requested_history = None;
        }
        if all
            || self
                .state
                .edit_history
                .as_ref()
                .is_some_and(|h| removed.contains_key(&h.item))
        {
            self.state.edit_history = None;
        }
        if all || !removed.is_empty() {
            self.cancel_private_export();
        }
        let clean = |rows: &mut Arc<Vec<Arc<ChatMessage>>>| {
            let gone: HashSet<_> = rows
                .iter()
                .filter(|m| m.deleted && (all || removed.get(&m.item) == Some(&true)))
                .map(|m| m.item.clone())
                .collect();
            let quoted = |m: &ChatMessage| {
                m.reply
                    .as_ref()
                    .and_then(|r| r.item.as_ref())
                    .is_some_and(|id| gone.contains(id) || removed.get(id) == Some(&true))
            };
            let badge =
                |m: &ChatMessage| m.has_edit_history && (all || removed.contains_key(&m.item));
            if gone.is_empty() && !rows.iter().any(|m| badge(m) || quoted(m)) {
                return;
            }
            Arc::make_mut(rows).retain_mut(|m| {
                if gone.contains(&m.item) {
                    return false;
                }
                if quoted(m) {
                    Arc::make_mut(m).reply = None;
                }
                if badge(m) {
                    Arc::make_mut(m).has_edit_history = false;
                }
                true
            });
        };
        clean(&mut self.state.messages);
        if let Some(aside) = &mut self.state.aside {
            clean(&mut aside.messages);
        }
        for shown in &mut self.shown {
            clean(&mut shown.messages);
        }
    }

    fn apply_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            #[cfg(feature = "discord")]
            Event::DiscordScoped { generation, event } => {
                if generation != self.discord_generation.0 {
                    return vec![];
                }
                return self.apply_event(*event);
            }
            #[cfg(feature = "discord")]
            Event::DiscordAccounts { accounts, active } => {
                self.state.discord_accounts = accounts;
                if self.state.discord_linked
                    && let Some(active) = active
                    && self.state.discord_user.is_none()
                {
                    self.state.discord_user = Some(active);
                }
                return vec![];
            }
            #[cfg(feature = "discord")]
            Event::DiscordSwitched {
                generation,
                active,
                accounts,
            } => return self.discord_switched(generation, active, accounts),
            #[cfg(feature = "discord")]
            Event::DiscordSwitchFailed { error } => {
                self.state.switching_account = false;
                if self.state.manage_accounts_open {
                    self.state.manage_accounts_error = Some(error);
                } else {
                    self.state.notice = Some(error);
                }
                return vec![];
            }
            Event::InteractionModal(modal) => self.open_interaction_modal(modal),
            Event::InteractionFailed { nonce, reason } => {
                self.interaction_answered(&nonce, Some(reason), false)
            }
            Event::InteractionSucceeded(nonce) => self.interaction_answered(&nonce, None, false),
            Event::InteractionSettled(nonce) => self.interaction_answered(&nonce, None, true),
            // Phase 1 of the bot commands: application/commands.rs.
            Event::InteractionCreated { .. }
            | Event::CommandIndex { .. }
            | Event::CommandIndexChanged { .. }
            | Event::AutocompleteChoices { .. } => return self.command_event(event),
            Event::Voice(mut state) => {
                if state.error_id != 0
                    && state.error_id == self.state.voice.error_id
                    && self.state.voice.error.is_none()
                {
                    state.error = None;
                } else if state.error.is_none()
                    && state.active()
                    && state.phase != Phase::Leaving
                    && self.state.voice.error.is_some()
                    && self.state.voice.error_id > state.error_id
                {
                    // Preserve active UI-reported notices (e.g. moderator mute/deafen alert)
                    // until the UI timeout or DismissVoiceError clears them.
                    state.error = self.state.voice.error.clone();
                    state.error_id = self.state.voice.error_id;
                }
                self.check_call_snapshot(&state);
                let sounds = call_sounds(&self.state.voice, &state);
                // Someone moved the call to another channel, as a bot does
                // from one that makes rooms: its view goes along.
                if let (Some(from), Some(to)) = (&self.state.voice.room, &state.room)
                    && from != to
                    && self.state.voice.active()
                    && self.state.selected.as_ref() == Some(from)
                {
                    self.pending_open = Some(to.clone());
                }
                // The call a stream waited for failed to join, or was left.
                if let Some((room, _)) = &self.state.pending_watch
                    && self.state.voice.room.as_ref() == Some(room)
                    && state.room.as_ref() != Some(room)
                {
                    self.state.pending_watch = None;
                }
                // The same for a video call's camera.
                if let Some(room) = &self.state.pending_camera
                    && self.state.voice.room.as_ref() == Some(room)
                    && state.room.as_ref() != Some(room)
                {
                    self.state.pending_camera = None;
                }
                let mut rollback_fake_deafen = false;
                if !state.active() {
                    self.fake_deafen_desired = None;
                } else if self.fake_deafen_plugin_disabled && state.fake_deafen {
                    self.fake_deafen_desired = Some(false);
                    rollback_fake_deafen = true;
                } else if self.fake_deafen_desired == Some(state.fake_deafen) {
                    self.fake_deafen_desired = None;
                }
                let joining_voice = state.active() && !self.state.voice.active();
                self.state.voice = state;
                let mut effects = sounds;
                if rollback_fake_deafen {
                    effects.push(Effect::Backend(Command::Voice(voice::Command::FakeDeafen(
                        false,
                    ))));
                }
                if joining_voice && self.state.account_profile.is_none() {
                    effects.extend(self.load_own_profile());
                }
                effects.extend(self.watch_when_connected());
                effects.extend(self.film_when_connected());
                return effects;
            }
            Event::Connected {
                user,
                trusted,
                storage,
            } => {
                self.state.account = Some(user);
                self.state.trusted = trusted;
                self.state.storage = Some(storage);
                self.state.busy = false;
                self.state.notice = None;
            }
            Event::Rooms(index) => {
                // Those that didn't change stay shared with the state's.
                chat::share_list(&mut self.matrix_rooms, index.rooms);
                chat::share_list(&mut self.matrix_servers, index.servers);
                return self.show_lists();
            }
            Event::Image {
                room,
                item,
                index,
                picture,
            } => {
                if let Some(viewer) = &mut self.state.viewer
                    && viewer.room == room
                    && viewer.item == item
                {
                    viewer.pictures.insert(index, Some(picture));
                }
            }
            Event::Picture { url, picture } => self.keep_picture(url, picture),
            Event::Video(video) => {
                self.state.video = video.filter(|video| {
                    self.state.selected.as_ref() == Some(&video.room)
                        || self
                            .state
                            .aside
                            .as_ref()
                            .is_some_and(|aside| aside.room == video.room)
                });
            }
            // Do Not Disturb holds back message notifications, as in Discord.
            Event::Notify(_) if self.state.do_not_disturb() => {}
            Event::Notify(notification) => return vec![Effect::Notify(self.alert(notification))],
            Event::Typing { room, names } => {
                if names.is_empty() {
                    self.state.typing.remove(&room);
                    self.state.typing_colors.remove(&room);
                } else {
                    self.state.typing.insert(room, names);
                }
            }
            Event::TypingColors { room, colors } => {
                if colors.is_empty() {
                    self.state.typing_colors.remove(&room);
                } else {
                    self.state
                        .typing_colors
                        .insert(room, colors.into_iter().collect());
                }
            }
            #[cfg(feature = "discord")]
            Event::Discord(snapshot) => return self.show_snapshot(snapshot),
            Event::Timeline { room, messages }
                if self
                    .state
                    .aside
                    .as_ref()
                    .is_some_and(|aside| aside.room == room) =>
            {
                let mut effects = self.aside_timeline(messages);
                effects.extend(self.auto_translate_timeline(&room));
                return effects;
            }
            Event::Timeline { room, messages } => {
                // A window on its way replaces what showed before.
                if self.state.selected.as_ref() == Some(&room) && !self.focusing {
                    // A backend can drop its oldest messages, as Discord does
                    // after missing many; what came before them loads again.
                    if let Some(first) = self.state.messages.first()
                        && !messages.iter().any(|message| message.item == first.item)
                    {
                        self.state.history_start = false;
                    }
                    self.state.room_ready = true;
                    self.state.messages = self.without_blocked(Arc::new(messages));
                    self.show_sent_commands();
                    let mut effects = self.place_unread();
                    effects.extend(self.seek());
                    effects.extend(self.read_latest());
                    effects.extend(self.auto_translate_timeline(&room));
                    return effects;
                }
            }
            Event::RoomError { room, message } => {
                if self.state.selected.as_ref() == Some(&room)
                    || self
                        .state
                        .aside
                        .as_ref()
                        .is_some_and(|aside| aside.room == room)
                {
                    self.state.notice = Some(message);
                }
            }
            Event::Profile { user, result } => return self.show_fetched_profile(user, result),
            Event::ActivityFeed(entries) => return self.show_activity_feed(entries),
            Event::ActivityFeedDue => return self.activity_feed_due(),
            Event::ActivityPeople { room, people } => self.show_activity_people(room, people),
            Event::KeptProfile { user, profile } => return self.show_kept_profile(user, profile),
            Event::Wishlist { id, wishlist } => self.wishlist_loaded(&id, wishlist),
            Event::ProfileBoard { user, widgets } => self.profile_board_named(&user, widgets),
            Event::ProfileRecent { user, recent } => self.profile_recent_came(&user, recent),
            Event::Presence {
                user,
                presence,
                activity,
                activities,
            } => self.apply_presence(&user, presence, activity, activities),
            Event::BadgeLevels { user, badges } => self.show_badge_levels(&user, badges),
            Event::ProfileFrame { user, sku, frame } => {
                self.show_profile_frame(&user, &sku, &frame)
            }
            Event::ProfileEffect(effect) => {
                // The few of the cards seen lately.
                let profile_effects = &mut self.state.profile_effects;
                profile_effects.retain(|kept| kept.sku != effect.sku);
                profile_effects.push(effect);
                if profile_effects.len() > 8 {
                    profile_effects.remove(0);
                }
            }
            Event::Members { room, members } => {
                // A list that came stays when a later check finds none came.
                let listed = members.is_err() && matches!(self.state.members, Some(Ok(_)));
                if self.state.selected.as_ref() == Some(&room) && !listed {
                    self.state.members = Some(members);
                    self.state.members_version = self.state.members_version.wrapping_add(1);
                }
            }
            Event::People {
                query,
                discord,
                people,
            } => {
                if let Some(new_dm) = &mut self.state.new_dm
                    && new_dm.query.trim() == query.trim()
                {
                    if discord {
                        new_dm.discord = people;
                    } else {
                        new_dm.matrix = people;
                    }
                }
            }
            Event::DmStarted(Ok(room)) => {
                if self.state.new_dm.is_some() || std::mem::take(&mut self.starting_dm) {
                    self.state.new_dm = None;
                    self.pending_open = Some(room);
                }
            }
            Event::ThreadOpened { room, result } => self.thread_opened(room, result),
            Event::Pins { room, result } => self.pins_came(room, result),
            Event::PeekHistory {
                room,
                request,
                result,
            } => self.peek_history_came(room, request, result),
            Event::StreamPreview {
                room,
                user,
                request,
                picture,
                unavailable,
            } => self.stream_preview_came(room, user, request, picture, unavailable),
            Event::GifCategories(result) => self.gif_categories_came(result),
            Event::Gifs { query, result } => self.gifs_came(query, result),
            Event::GifSuggestions { query, terms } => self.gif_suggestions_came(query, terms),
            Event::FavoriteGifs(result) => return self.favorite_gifs_came(result),
            Event::KeptFavoriteGifs(favorites) => self.kept_favorite_gifs_came(favorites),
            Event::PlacesUsed(result) => self.state.places_used.came(result),
            Event::DiscordEmojis(emojis) => {
                let (known, now) = (&mut self.state.discord_emojis, crate::clock::now_ms());
                if let Some(favorites) = emojis.favorites {
                    known.favorites = favorites;
                }
                if let Some(used) = emojis.used {
                    known.frequent = place_search::rank_emojis(used, now);
                }
                if let Some(reactions) = emojis.reactions {
                    known.reactions = place_search::rank_emojis(reactions, now);
                }
            }
            Event::GifPicture { url, picture } => self.gif_picture_came(url, picture),
            Event::StickerPacks(result) => return self.sticker_packs_came(result),
            Event::KeptStickerPacks(packs) => return self.kept_sticker_packs_came(packs),
            Event::StickerPicture { url, picture } => self.sticker_picture_came(url, picture),
            Event::StickerSent { room, result } => self.sticker_sent(room, result),
            Event::Reactors {
                item,
                key,
                after,
                limit,
                result,
                ..
            } => self.reactors_came(item, key, after, limit, result),
            Event::Threads {
                room,
                query,
                offset,
                result,
                starters,
            } => return self.threads_came(room, query, offset, result, starters),
            Event::Posts { room, result } => return self.posts_came(room, result),
            Event::ThreadStarted { room, result } => return self.thread_started(room, result),
            Event::ForumPosted { room, result } => return self.forum_posted(room, result),
            Event::Found {
                request,
                offset,
                result,
            } => return self.found(request, offset, result),
            Event::SearchPreview {
                request,
                item,
                index,
                preview,
            } => self.search_preview(request, item, index, preview),
            Event::Topic { room, topic } => {
                if self.state.selected.as_ref() == Some(&room) {
                    self.state.topic = topic;
                }
            }
            Event::GroupChanged(result) => self.group_changed(result),
            Event::InviteMade { room, result } => {
                let made = result.is_ok();
                self.invite_made(room.clone(), result);
                if made {
                    return self.invites_after(&room);
                }
            }
            Event::InviteSent { result, .. } => self.invite_sent(result),
            Event::InviteResolved { code, result } => return self.invite_resolved(code, result),
            Event::MessageInviteResolved { code, result } => {
                let mut effects = Vec::new();
                match result {
                    Ok(preview) => {
                        if let Some(icon) = preview.icon.clone()
                            && !self.state.pictures.contains_key(&icon)
                        {
                            effects.push(Effect::Backend(Command::Discord(
                                DiscordCommand::Pictures(vec![icon]),
                            )));
                        }
                        self.state
                            .invite_cards
                            .insert(code, InviteCardState::Ready(Box::new(preview)));
                    }
                    Err(_) => {
                        self.state
                            .invite_cards
                            .insert(code, InviteCardState::Invalid);
                    }
                }
                return effects;
            }
            Event::ServerJoined { code, result } => return self.server_joined(code, result),
            Event::VerificationFormLoaded { guild, result } => {
                return self.verification_form_loaded(guild, result);
            }
            Event::VerificationSubmitted { guild, result } => {
                return self.verification_submitted(guild, result);
            }
            Event::OAuthResolved { query, result } => return self.oauth_resolved(query, result),
            Event::OAuthAuthorized { query, result } => {
                return self.oauth_authorized(query, result);
            }
            Event::EventResolved { event, result } => return self.event_resolved(event, result),
            Event::EventInterestSet {
                event,
                interested,
                result,
            } => return self.event_interest_set(event, interested, result),
            Event::GiftResolved { code, result } => return self.gift_resolved(code, result),
            Event::GiftRedeemed { code, result } => return self.gift_redeemed(code, result),
            Event::ChannelLoaded { room, result } => self.channel_settings_loaded(&room, result),
            Event::ChannelSaved(result) => {
                if !self.channel_settings_saved(&result) {
                    self.channel_saved(result);
                }
            }
            Event::OverwritesChanged { room, result } => self.overwrites_changed(room, result),
            Event::OverwriteNames { room, members } => self.overwrite_names(room, members),
            Event::Left { place, result } => self.left(place, result),
            Event::ServerDeleted { server, result } => self.server_deleted(server, result),
            Event::ServerTransferred { server, result } => self.server_transferred(server, result),
            Event::ServerPincodeSent { server, result } => self.server_pincode_sent(server, result),
            Event::OwnProfile { server, result } => return self.own_profile_loaded(server, result),
            Event::ProfilePicture { kind, path, result } => {
                self.profile_picture_read(kind, path, result);
            }
            Event::ProfileSaved { server, result } => return self.profile_saved(server, result),
            #[cfg(feature = "discord")]
            Event::AccountEdited { id, result } => return self.account_edited(id, result),
            #[cfg(feature = "discord")]
            Event::AccountMfaRequired {
                request,
                id,
                methods,
            } => {
                return self.account_mfa_required(request, id, methods);
            }
            Event::MfaRequired { id, methods } => return self.mfa_required(id, methods),
            Event::MfaFinished { id, result } => return self.mfa_finished(id, result),
            Event::MfaTexted { id, result } => self.mfa_texted(id, result),
            Event::ServerSettingsLoaded {
                server,
                section,
                result,
            } => self.server_settings_loaded(server, section, result),
            Event::ServerPicture { kind, path, result } => {
                self.server_picture_read(kind, path, result);
            }
            Event::ServerSettingsChanged { server, settings } => {
                self.server_settings_changed(server, *settings);
            }
            Event::ServerSettingsSaved { server, result } => {
                self.server_settings_saved(server, result);
            }
            Event::ServerRoleChanged { server, role } => {
                self.server_role_changed(server, Some(*role), None);
            }
            Event::ServerRoleDeleted { server, role } => {
                self.server_role_changed(server, None, Some(role));
            }
            Event::BansLoaded {
                server,
                searched,
                result,
            } => self.bans_loaded(server, searched, result),
            Event::Unbanned {
                server,
                user,
                result,
            } => self.unbanned(server, user, result),
            Event::AuditLogLoaded {
                server,
                query,
                result,
            } => self.audit_log_loaded(server, query, result),
            Event::MembersFound {
                server,
                query,
                result,
            } => return self.members_found(server, query, result),
            Event::MembersIndexing { server, query } => self.members_indexing(server, query),
            Event::InvitesLoaded { server, result } => self.invites_loaded(server, result),
            Event::InviteRevoked {
                server,
                code,
                result,
            } => self.invite_revoked(server, code, result),
            Event::ServerPaused { server, result } => self.server_paused(server, result),
            Event::ServerPreview { server, result } => self.show_server_preview(server, result),
            Event::EmojisChanged {
                server,
                upload,
                result,
                emojis,
            } => return self.emojis_changed(server, upload, result, emojis),
            Event::StickersChanged {
                server,
                form,
                result,
                stickers,
            } => return self.stickers_changed(server, form, result, stickers),
            Event::ServerStickers { server, stickers } => self.server_stickers(server, stickers),
            Event::ServerBan {
                server,
                ban,
                banned,
            } => self.server_ban(server, *ban, banned),
            Event::RoleHolders {
                server,
                role,
                result,
                count,
            } => self.role_holders(server, role, result, count),
            Event::RoleCandidates {
                server,
                query,
                members,
            } => {
                if !self.overwrite_candidates(&server, &query, &members) {
                    self.role_candidates(server, query, members);
                }
            }
            Event::FriendAdded(outcome) => {
                if let Some(dialog) = &mut self.state.add_friend {
                    dialog.sending = false;
                    dialog.outcome = Some(outcome);
                }
            }
            Event::DiscordUnlinked => return self.forget_discord(),
            Event::Note { user, result } => {
                if let Ok(note) = &result {
                    for view in [&mut self.state.profile, &mut self.state.panel_profile]
                        .into_iter()
                        .flatten()
                        .filter(|view| view.profile.id == user)
                    {
                        view.profile.note.clone_from(note);
                    }
                }
                if let Some(dialog) = self
                    .state
                    .person_dialog
                    .as_mut()
                    .filter(|dialog| dialog.user == user && dialog.ask == PersonAsk::Note)
                {
                    match result {
                        Ok(note) => dialog.text = Some(note),
                        Err(error) => {
                            dialog.text = Some(String::new());
                            dialog.error = Some(format!("Couldn't load your note: {error}"));
                        }
                    }
                }
            }
            Event::PersonSaved(result) => {
                if let Some(dialog) = &mut self.state.person_dialog {
                    match result {
                        // Members shows the change.
                        Ok(()) => {
                            self.state.person_dialog = None;
                            return self.members_again();
                        }
                        Err(error) => {
                            dialog.saving = false;
                            dialog.error = Some(error);
                        }
                    }
                }
            }
            Event::CustomStatusSet(Ok(())) => {
                self.state.status_editor = None;
            }
            Event::StatusSet(result) => {
                if let Err(error) = result {
                    self.state.notice = Some(format!("Couldn't change your status: {error}"));
                }
            }
            Event::SoundboardVolumeSet(Err(error)) => {
                self.state.notice = Some(format!("Couldn't change the soundboard volume: {error}"));
            }
            Event::JoinSoundSet(Err(error)) => {
                self.state.notice = Some(format!("Couldn't change your entrance sound: {error}"));
            }
            Event::SoundboardVolumeSet(Ok(())) | Event::JoinSoundSet(Ok(())) => {}
            Event::SoundCatalog(result) => match result {
                Ok(groups) => {
                    // The sounds' custom emoji, for the chooser.
                    let pictures = groups
                        .iter()
                        .flat_map(|group| &group.sounds)
                        .filter_map(|sound| sound.picture.clone())
                        .collect();
                    self.state.sound_catalog = Some(groups);
                    return self.load_pictures(pictures);
                }
                Err(error) => {
                    self.state.notice =
                        Some(format!("Couldn't list the soundboard's sounds: {error}"));
                }
            },
            Event::ShowGameSet(result) => {
                if let Err(error) = result {
                    self.state.discord_show_game = !self.state.discord_show_game;
                    self.state.notice = Some(format!(
                        "Couldn't change sharing the game you play: {error}"
                    ));
                }
            }
            Event::CustomStatusSet(Err(error)) => {
                if let Some(editor) = &mut self.state.status_editor {
                    editor.saving = false;
                    editor.error = Some(error);
                }
            }
            Event::DmStarted(Err(error)) => {
                if let Some(new_dm) = &mut self.state.new_dm {
                    new_dm.starting = false;
                    new_dm.error = Some(error);
                } else if std::mem::take(&mut self.starting_dm) {
                    self.pending_call = false;
                    self.pending_message = None;
                    self.state.notice = Some(error);
                }
            }
            Event::RoleMembers {
                room,
                role,
                name,
                color,
                members,
            } => {
                if self.state.selected.as_ref() == Some(&room)
                    && let Some(view) = self.state.role.as_mut().filter(|view| view.id == role)
                {
                    view.name = name;
                    view.color = color;
                    view.members = Some(members);
                }
            }
            Event::MentionGroups { room, groups } => {
                if self.state.selected.as_ref() == Some(&room) {
                    self.state.mention_groups = groups;
                }
            }
            Event::MemberMatches {
                room,
                query,
                members,
            } => {
                self.select_member_matches(&room, &query, &members);
                if self.state.selected.as_ref() == Some(&room) {
                    for member in members {
                        if !self
                            .state
                            .found_members
                            .iter()
                            .any(|known| known.id == member.id)
                        {
                            self.state.found_members.push(member);
                        }
                    }
                }
            }
            Event::HistoryLoaded {
                room,
                direction,
                history,
            } => {
                if self
                    .state
                    .aside
                    .as_ref()
                    .is_some_and(|aside| aside.room == room)
                {
                    self.aside_history(direction, history);
                } else if self.state.selected.as_ref() == Some(&room) {
                    return self.history_loaded(direction, history);
                }
            }
            Event::SendResult { room, body, result } => {
                if self.state.sending.as_ref() == Some(&room) {
                    self.state.sending = None;
                }
                let is_quick_gif = self
                    .quick_sent_gif
                    .as_ref()
                    .is_some_and(|(r, u)| r == &room && u == &body);
                if is_quick_gif {
                    self.quick_sent_gif = None;
                }
                let sent = if is_quick_gif {
                    body
                } else {
                    self.sent_draft.take().unwrap_or(body)
                };
                let files = if is_quick_gif {
                    Vec::new()
                } else {
                    std::mem::take(&mut self.sent_files)
                };
                match result {
                    Ok(()) => {
                        if self.state.drafts.get(&room) == Some(&sent) {
                            self.state.drafts.remove(&room);
                        }
                        if let Some(staged) = self.state.staged.get_mut(&room) {
                            staged.retain(|file| !files.contains(&file.path));
                        }
                        if matches!(self.state.compose.get(&room), Some(Compose::Reply { .. })) {
                            self.state.compose.remove(&room);
                        }
                        self.state.notice = None;
                    }
                    Err(error) => self.state.notice = Some(error.into()),
                }
            }
            Event::SendRefused {
                room,
                body,
                files,
                reason,
                ..
            } => {
                if self.state.sending.as_ref() == Some(&room) {
                    self.state.sending = None;
                }
                let is_quick_gif = self
                    .quick_sent_gif
                    .as_ref()
                    .is_some_and(|(r, u)| r == &room && u == &body);
                if is_quick_gif {
                    self.quick_sent_gif = None;
                }
                if !is_quick_gif
                    && self.state.drafts.get(&room).is_none_or(String::is_empty)
                    && !body.is_empty()
                {
                    self.state.drafts.insert(room.clone(), body);
                }
                if self.state.staged.get(&room).is_none_or(Vec::is_empty) && !files.is_empty() {
                    let limit = self
                        .state
                        .rooms
                        .iter()
                        .find(|listed| listed.id == room)
                        .map_or(u64::MAX, |listed| listed.upload_limit);
                    let mut restored = Vec::with_capacity(files.len());
                    for file in files {
                        if let Ok(mut staged) = chat::Staged::read(file.path, limit) {
                            staged.spoiler = file.spoiler;
                            restored.push(staged);
                        }
                    }
                    if !restored.is_empty() {
                        self.state.staged.insert(room.clone(), restored);
                    }
                }
                self.state.composer_error = Some((room, reason));
            }
            Event::EditResult { room, item, result } => {
                if self.state.sending.as_ref() == Some(&room) {
                    self.state.sending = None;
                }
                match result {
                    Ok(()) => {
                        if matches!(self.state.compose.get(&room), Some(Compose::Edit { item: target, .. }) if target == &item)
                        {
                            self.finish_compose(&room);
                        }
                        self.state.notice = None;
                    }
                    Err(error) => self.state.notice = Some(error),
                }
            }
            Event::Forwarded { room, result } => self.forwarded(room, result),
            Event::PollPosted { room, result } => self.poll_posted(room, result),
            Event::Draft { room, body } => {
                // Text typed since opening the room wins over the saved draft.
                if self.state.drafts.get(&room).is_none_or(String::is_empty)
                    && !self.state.compose.contains_key(&room)
                {
                    self.state.drafts.insert(room, body);
                }
            }
            Event::Saved { name, result, .. } => {
                self.state.notice = Some(match result {
                    Ok(()) => {
                        if crate::clock::language() == crate::clock::Language::Russian {
                            format!("Файл {name} сохранён.")
                        } else {
                            format!("Saved {name}.")
                        }
                    }
                    Err(error) => error.into(),
                });
            }
            // Asked for just now, from the conversation or the thread beside it.
            Event::Copied(picture) => match picture {
                Ok(picture) => return vec![Effect::CopyPicture(picture)],
                Err(error) => self.state.notice = Some(error.into()),
            },
            Event::Trust { trusted, error } => {
                self.state.busy = false;
                self.state.trusted = trusted;
                self.state.notice = error.map(str::to_owned).or_else(|| {
                    (!trusted).then(|| {
                        crate::clock::tr(
                            "This device is still unverified. Verify it in another client or enter your recovery key.",
                            "Это устройство ещё не подтверждено. Подтвердите его в другом клиенте или введите ключ восстановления.",
                        )
                        .into()
                    })
                });
            }
            Event::Sync(online) => self.state.online = online,
            Event::Error(error) => {
                self.state.busy = false;
                self.state.notice = Some(error);
            }
            Event::LoggedOut => self.reset(),
            Event::LogInvalidated { all, items } => {
                self.invalidate_logger(all, items);
            }
            Event::EditHistory {
                room,
                item,
                request,
                history,
            } => {
                if self.state.message_logger
                    && request == self.history_request
                    && self
                        .requested_history
                        .as_ref()
                        .is_some_and(|(r, i)| r == &room && i == &item)
                {
                    self.requested_history = None;
                    if self.state.room_of(&item) == Some(&room) {
                        self.state.profile = None;
                        self.state.edit_history =
                            history.filter(|h| h.room == room && h.item == item);
                    }
                }
            }
            Event::ExportProgress {
                room,
                request,
                fetched,
            } => {
                self.export_progress_came(room, request, fetched);
            }
            Event::ExportHistoryReady {
                room,
                request,
                messages,
                truncated,
                error,
            } => {
                return self.export_history_ready(room, request, messages, truncated, error);
            }
            Event::ReportMessageMenu { request, result } => {
                self.on_report_menu_event(request, result);
            }
            Event::MessageReported { request, result } => {
                self.on_message_reported_event(request, result);
            }
        }
        vec![]
    }

    fn start(&mut self, start: chat::Start) -> Vec<Effect> {
        self.state.busy = true;
        self.state.notice = Some(if cfg!(feature = "matrix") {
            crate::clock::tr("Connecting to Matrix...", "Подключение к Matrix...").into()
        } else {
            crate::clock::tr("Connecting to Discord...", "Подключение к Discord...").into()
        });
        vec![Effect::Start(start)]
    }

    /// Whether the Discord account has Nitro, which join sounds need.
    pub fn discord_nitro(&self) -> bool {
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            return snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.premium_type > 0);
        }
        false
    }

    /// The server whose emoji this is, by its server id, when it is one's this
    /// account is in; an emoji's card names it.
    pub fn emoji_server(&self, id: &str) -> Option<String> {
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            return snapshot
                .servers
                .iter()
                .find(|server| server.emojis.iter().any(|emoji| emoji.id == id))
                .map(|server| discord::server_id(&server.id));
        }
        #[cfg(not(feature = "discord"))]
        let _ = id;
        None
    }

    /// Every custom emoji of every server the account is in, by server, the
    /// room's own server first, each saying whether this account may use it in
    /// the room it is looking at. The picker shows all of them, the ones it may
    /// not use greyed as Discord's does; everything else uses
    /// [`Application::usable_emoji`].
    pub fn emoji_sets(&self) -> Vec<chat::EmojiSet> {
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            let here = self
                .state
                .selected
                .as_deref()
                .and_then(discord::parse_room)
                .map(|(guild, _)| guild);
            let nitro = snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.premium_type > 0);
            // Another server's emoji need Nitro, and in a server's channel
            // Use External Emojis too, as Discord's client has them.
            let external = nitro && self.may_use_external(chat::Permission::UseExternalEmojis);
            let mut servers: Vec<_> = snapshot.servers.iter().collect();
            servers.sort_by_key(|server| Some(server.id.as_str()) != here);
            return servers
                .into_iter()
                .map(|server| {
                    let ours = Some(server.id.as_str()) == here;
                    chat::EmojiSet {
                        id: server.id.clone(),
                        server: server.name.clone(),
                        icon: server.icon.clone(),
                        emoji: server
                            .emojis
                            .iter()
                            .filter(|emoji| emoji.available)
                            .map(|emoji| chat::CustomEmoji {
                                text: format!(":{}:", emoji.name),
                                id: emoji.id.clone(),
                                animated: emoji.animated,
                                usable: if ours {
                                    nitro || !emoji.animated
                                } else {
                                    external
                                },
                                picture: yapfast_discord::ready::custom_emoji(
                                    &emoji.id,
                                    emoji.animated,
                                    chat::EMOJI_PICTURE_SIZE,
                                ),
                            })
                            .collect(),
                    }
                })
                .filter(|set| !set.emoji.is_empty())
                .collect();
        }
        vec![]
    }

    /// Emoji in the timeline and thread rows reported by the UI's viewports.
    /// Those reports already include their short scroll margins. Animation
    /// pins must not cover the entire loaded history: picker downloads could
    /// otherwise make off-screen message animations unevictable.
    pub fn visible_message_emoji(&self) -> impl Iterator<Item = &chat::CustomEmoji> {
        fn shown<'a>(messages: &'a [Arc<ChatMessage>], ids: &[String]) -> &'a [Arc<ChatMessage>] {
            visible_range(messages, ids).map_or(&[], |range| &messages[range])
        }
        let timeline = shown(&self.state.messages, &self.visible_messages);
        let aside = self
            .state
            .aside
            .as_ref()
            .map_or(&[][..], |aside| shown(&aside.messages, &self.aside_visible));
        timeline
            .iter()
            .chain(aside)
            .flat_map(|message| &message.emoji)
    }

    /// The custom emoji among `ids`, as [`Application::emoji_sets`] has them,
    /// each saying whether this account may use it in the selected room, made
    /// for those alone: the picker asks for the ones near what it shows each
    /// time a row scrolls in, and making every server's emoji for that cost
    /// more than the scroll did.
    pub fn emoji_by_id(&self, ids: &HashSet<&str>) -> Vec<chat::CustomEmoji> {
        #[cfg(feature = "discord")]
        if let Some(snapshot) = &self.discord {
            if ids.is_empty() {
                return Vec::new();
            }
            let here = self
                .state
                .selected
                .as_deref()
                .and_then(discord::parse_room)
                .map(|(guild, _)| guild);
            let nitro = snapshot
                .account
                .as_ref()
                .is_some_and(|account| account.premium_type > 0);
            return snapshot
                .servers
                .iter()
                .flat_map(|server| {
                    let ours = Some(server.id.as_str()) == here;
                    server
                        .emojis
                        .iter()
                        .filter(|emoji| emoji.available && ids.contains(emoji.id.as_str()))
                        .map(move |emoji| (emoji, nitro || (ours && !emoji.animated)))
                })
                .map(|(emoji, usable)| chat::CustomEmoji {
                    text: format!(":{}:", emoji.name),
                    id: emoji.id.clone(),
                    animated: emoji.animated,
                    usable,
                    picture: yapfast_discord::ready::custom_emoji(
                        &emoji.id,
                        emoji.animated,
                        chat::EMOJI_PICTURE_SIZE,
                    ),
                })
                .collect();
        }
        #[cfg(not(feature = "discord"))]
        let _ = ids;
        Vec::new()
    }

    /// The custom emoji this account may use in the selected room, by server, the
    /// room's own server first: with Nitro every server's, and without it only
    /// that server's, none animated.
    pub fn usable_emoji(&self) -> Vec<chat::EmojiSet> {
        self.emoji_sets()
            .into_iter()
            .map(|set| chat::EmojiSet {
                emoji: set.emoji.into_iter().filter(|emoji| emoji.usable).collect(),
                ..set
            })
            .filter(|set| !set.emoji.is_empty())
            .collect()
    }

    /// The `count` reactions this device adds most, then the defaults.
    pub fn frequent_reactions(&self, count: usize) -> Vec<String> {
        let mut used: Vec<_> = self.reaction_uses.iter().collect();
        used.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let mut frequent: Vec<String> = Vec::with_capacity(count);
        for key in used
            .into_iter()
            .map(|(key, _)| key.as_str())
            .chain(DEFAULT_REACTIONS)
        {
            if frequent.len() == count {
                break;
            }
            if !frequent.iter().any(|known| known == key) {
                frequent.push(key.to_owned());
            }
        }
        frequent
    }

    /// Asks for the pictures a picker draws that are not on screen.
    fn wanted_pictures(&mut self, urls: Vec<String>) -> Vec<Effect> {
        // What the window has needs no asking; one that failed is asked for
        // again the next time a picker lays its rail out, rather than staying
        // missing for the session.
        let urls: Vec<String> = urls
            .into_iter()
            .filter(|url| !url.is_empty() && !self.state.pictures.contains_key(url))
            .collect();
        if urls.is_empty() {
            return vec![];
        }
        vec![Effect::Backend(Command::Discord(DiscordCommand::Pictures(
            urls,
        )))]
    }

    /// An emoji's star: puts it among the Discord account's favourites, last,
    /// or takes it out, as Discord's client does, which keeps at most
    /// [`yapfast_discord::frecency::MOST_FAVORITE_EMOJIS`]; every client of the
    /// account shares them.
    #[cfg(feature = "discord")]
    pub(super) fn favorite_emoji(&mut self, name: String) -> Vec<Effect> {
        if name.is_empty() || self.state.preview {
            return vec![];
        }
        let favorites = &mut self.state.discord_emojis.favorites;
        match favorites.iter().position(|known| *known == name) {
            Some(index) => {
                favorites.remove(index);
            }
            None if favorites.len() >= yapfast_discord::frecency::MOST_FAVORITE_EMOJIS => {
                let limit = yapfast_discord::frecency::MOST_FAVORITE_EMOJIS;
                self.state.notice = Some(
                    if crate::clock::language() == crate::clock::Language::Russian {
                        format!("Можно добавить не более {limit} избранных эмодзи.")
                    } else {
                        format!("You can have up to {limit} favourite emoji.")
                    },
                );
                return vec![];
            }
            None => favorites.push(name),
        }
        vec![Effect::Backend(Command::Discord(
            DiscordCommand::SetFavoriteEmojis(favorites.clone()),
        ))]
    }

    #[cfg(not(feature = "discord"))]
    pub(super) fn favorite_emoji(&mut self, _name: String) -> Vec<Effect> {
        vec![]
    }

    /// How often this device added each reaction, for an adapter to keep across runs.
    pub fn reaction_uses(&self) -> &HashMap<String, u32> {
        &self.reaction_uses
    }

    /// Restore counts kept from [`Self::reaction_uses`], keeping any higher count.
    pub fn remember_reaction_uses(&mut self, uses: HashMap<String, u32>) {
        for (key, count) in uses {
            let known = self.reaction_uses.entry(key).or_default();
            *known = (*known).max(count);
        }
    }

    /// Keeps the Discord channel on screen as it is, to show again at once.
    fn remember_view(&mut self) {
        let Some(room) = self.state.selected.clone() else {
            return;
        };
        if !self.state.shows_text()
            || !self.state.room_ready
            || self.state.preview
            || Network::of(&room) != Network::Discord
        {
            return;
        }
        self.shown.retain(|shown| shown.room != room);
        // A window of older messages goes; the room shows its newest again.
        if self.state.detached || self.focusing {
            return;
        }
        self.shown.push(Shown {
            room,
            messages: Arc::new(shelved(&self.state.messages)),
            members: self.state.members.clone(),
        });
        if self.shown.len() > SHOWN {
            self.shown.remove(0);
        }
    }

    /// Each server's last selected channel, by server ID, for an adapter to keep
    /// across runs.
    pub fn last_channels(&self) -> HashMap<String, String> {
        self.last_selected
            .iter()
            .filter_map(|(navigation, room)| match navigation {
                Navigation::Server(server) => Some((server.clone(), room.clone())),
                Navigation::DirectMessages => None,
            })
            .collect()
    }

    /// Restore channels kept from [`Self::last_channels`]. A channel selected
    /// during this run wins, and a channel no longer joined is skipped on navigation.
    pub fn remember_channels(&mut self, channels: HashMap<String, String>) {
        for (server, room) in channels {
            self.last_selected
                .entry(Navigation::Server(server))
                .or_insert(room);
        }
    }
}

#[cfg(test)]
mod tests;
