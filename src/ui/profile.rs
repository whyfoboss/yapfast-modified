//! Profile cards and roles: their rows, presence and custom status lines,
//! and what a profile offers about friendship.

use super::*;

/// A bio with each custom emoji as its glyph where the emoji's picture has
/// arrived already, and as a blank of an emoji's width where it has not, so
/// the bio doesn't show `:name:` and then jump when the picture comes.
fn bio_with_emoji(bio: &str, emoji: &[yapfast_core::chat::CustomEmoji]) -> String {
    let mut out = crate::custom_emoji::text(bio, emoji);
    for each in emoji {
        if crate::custom_emoji::glyph(&each.id).is_none() {
            out = out.replace(&each.text, "\u{2003}");
        }
    }
    out
}

/// A running time as the activity panel words it: "for 12 min".
#[cfg(feature = "discord")]
fn running_for(started_ms: u64, now_ms: u64) -> String {
    let minutes = now_ms.saturating_sub(started_ms) / 60_000;
    if super::i18n::is_ru() {
        return match minutes {
            0 => "только что начато".to_owned(),
            1..=59 => format!("{minutes} мин."),
            60..=1439 => format!("{} ч.", minutes / 60),
            _ => format!("{} дн.", minutes / 1440),
        };
    }
    match minutes {
        0 => "just started".to_owned(),
        1..=59 => format!("for {minutes} min"),
        60..=1439 => format!("for {} hr", minutes / 60),
        _ => format!("for {} d", minutes / 1440),
    }
}

/// How long ago something finished as the activity panel words it, in
/// Discord's steps: "3h ago", "2d ago".
#[cfg(feature = "discord")]
pub(super) fn finished_ago(at_ms: u64, now_ms: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let seconds = now_ms.saturating_sub(at_ms) / 1000;
    if super::i18n::is_ru() {
        return match seconds {
            0..MINUTE => format!("{seconds} сек. назад"),
            MINUTE..HOUR => format!("{} мин. назад", seconds / MINUTE),
            _ if seconds < 12 * HOUR => format!("{} ч. назад", seconds / HOUR),
            _ if seconds < 9 * DAY => format!("{} дн. назад", (seconds / DAY).max(1)),
            _ if seconds < 28 * DAY => format!("{} нед. назад", seconds / (7 * DAY)),
            _ => format!("{} мес. назад", (seconds / (30 * DAY)).max(1)),
        };
    }
    match seconds {
        0..MINUTE => format!("{seconds}s ago"),
        MINUTE..HOUR => format!("{}m ago", seconds / MINUTE),
        _ if seconds < 12 * HOUR => format!("{}h ago", seconds / HOUR),
        _ if seconds < 9 * DAY => format!("{}d ago", (seconds / DAY).max(1)),
        _ if seconds < 28 * DAY => format!("{}w ago", seconds / (7 * DAY)),
        _ => format!("{}mo ago", (seconds / (30 * DAY)).max(1)),
    }
}

/// What the channel's Activity panel shows: Discord's feed, in its order, of
/// those `state.activity_people` says it may show. Between two channels of a
/// server the last answer shows until this one's comes.
#[cfg(feature = "discord")]
pub(super) fn activity_panel(
    state: &yapfast_core::application::AppState,
    room: &str,
    members: &[yapfast_core::chat::ChatMember],
    now_ms: u64,
    role_colors: bool,
) -> Vec<MemberActivityRow> {
    use yapfast_core::{
        chat::{ActivityKind, FeedEntry, Presence},
        discord::parse_room,
        yapfast_discord::activity_feed::Kind,
    };
    let Some((asked, people)) = &state.activity_people else {
        return Vec::new();
    };
    let server = |room| parse_room(room).map(|(server, _)| server);
    if server(asked) != server(room) {
        return Vec::new();
    }
    // What their presence says of it, which is more than the feed does.
    let doing = |member: &yapfast_core::chat::ChatMember, entry: &FeedEntry| {
        member
            .activities
            .iter()
            .find(|activity| match entry.kind {
                Kind::Game | Kind::Launched => {
                    activity.kind == ActivityKind::Playing && activity.name == entry.title
                }
                Kind::Listened => activity.kind == ActivityKind::Listening,
                Kind::Watched => activity.kind == ActivityKind::Watching,
                Kind::TopGame | Kind::TopArtist => false,
            })
            .cloned()
    };
    state
        .activity_feed
        .iter()
        .filter_map(|entry| {
            let person = people.iter().find(|person| person.id == entry.author)?;
            let live = entry.live_at(now_ms);
            let roster_member = members.iter().find(|member| *member.id == *entry.author);
            let member = live.then_some(roster_member).flatten();
            // Discord's client leaves out what someone offline "is" doing.
            if member.is_some_and(|member| member.presence == Some(Presence::Offline)) {
                return None;
            }
            let activity = member.and_then(|member| doing(member, entry));
            let since = match (entry.hours, entry.tracks) {
                (Some(hours), _) if entry.kind == Kind::TopGame => {
                    if super::i18n::is_ru() {
                        format!("Больше всего часов: {hours} ч.")
                    } else {
                        format!("Most played: {hours}h")
                    }
                }
                (_, Some(tracks)) if entry.kind == Kind::TopArtist => {
                    super::i18n::tracks_this_week(tracks)
                }
                _ if live => running_for(
                    activity
                        .as_ref()
                        .and_then(|activity| activity.start)
                        .unwrap_or(entry.at_ms),
                    now_ms,
                ),
                _ => finished_ago(entry.at_ms, now_ms),
            };
            let picture = activity
                .as_ref()
                .and_then(|activity| activity.large_image.as_deref())
                .or(entry.picture.as_deref())
                .unwrap_or_default();
            Some(MemberActivityRow {
                id: (*person.id).into(),
                name: (*person.name).into(),
                initial: initial(&person.name),
                tint: tint(&person.name),
                color: if role_colors {
                    role_color(roster_member.and_then(|member| member.color))
                } else {
                    Default::default()
                },
                has_color: role_colors
                    && roster_member.is_some_and(|member| member.color.is_some()),
                picture_url: (*person.avatar).into(),
                icon: match entry.kind {
                    Kind::Game | Kind::Launched => 1,
                    Kind::Listened => 2,
                    Kind::Watched => 3,
                    Kind::TopGame | Kind::TopArtist => 5,
                },
                live,
                game: (*entry.title).into(),
                since: since.into(),
                thumb_url: yapfast_core::yapfast_discord::activity::small_picture(picture)
                    .as_ref()
                    .into(),
            })
        })
        .collect()
}

/// The icon, bullet and replacing words of the line under a name for what
/// someone is doing; see `yapfast_discord::activity::subline`.
#[cfg(feature = "discord")]
pub(super) fn subline(
    activities: &[yapfast_core::chat::Activity],
    line: Option<&str>,
) -> (i32, bool, Option<String>) {
    let subline = yapfast_core::yapfast_discord::activity::subline(activities, line);
    (i32::from(subline.icon), subline.bullet, subline.name)
}

#[cfg(not(feature = "discord"))]
pub(super) fn subline(
    _activities: &[yapfast_core::chat::Activity],
    _line: Option<&str>,
) -> (i32, bool, Option<String>) {
    (0, false, None)
}

#[cfg(not(feature = "discord"))]
pub(super) fn activity_panel(
    _state: &yapfast_core::application::AppState,
    _room: &str,
    _members: &[yapfast_core::chat::ChatMember],
    _now_ms: u64,
    _role_colors: bool,
) -> Vec<MemberActivityRow> {
    Vec::new()
}

/// "1 mutual friend" or "5 mutual servers"; this account's own profile shares
/// its friends and servers with nobody, so there it says "1 friend" or
/// "5 servers".
fn mutual_count(count: usize, what: &str, shared: bool) -> String {
    super::i18n::mutual_label(count, what == "friend", shared)
}

/// Only mentions get a number; plain unread activity is a dot, because sync
/// does not deliver every message of a room that isn't open.
/// "Ann is", "Ann and Bob are", or "Ann, Bob and 3 others are".
/// What a profile or DM offers for a Discord friendship, as in
/// ProfileData.friend.
pub(super) fn friend_offer(relation: Relation) -> i32 {
    match relation {
        Relation::Stranger => 1,
        Relation::Outgoing => 2,
        Relation::Incoming => 3,
        Relation::Me | Relation::Friend | Relation::Bot => 0,
    }
}

/// The custom status as the account panel shows it: its words on one line,
/// after its emoji when that's Unicode, and the address of its custom emoji's
/// picture.
pub(super) fn status_line(status: &yapfast_core::chat::CustomStatus) -> (String, Option<String>) {
    let text = one_line(&status.text);
    match (&status.emoji, &status.emoji_id) {
        (_, Some(id)) => (text, yapfast_core::discord::emoji_picture(id)),
        (Some(emoji), None) if text.is_empty() => (emoji.clone(), None),
        (Some(emoji), None) => (format!("{emoji} {text}"), None),
        (None, None) => (text, None),
    }
}

/// A custom status or what someone is doing, as a row shows it: its words on
/// one line, and the address of its custom emoji's picture.
pub(super) fn activity_line(activity: Option<&str>) -> (SharedString, SharedString) {
    let (emoji, words) = activity.map_or((None, ""), yapfast_core::discord::status_parts);
    (one_line(words).into(), emoji.unwrap_or_default().into())
}

/// When ActivityClock's seconds start: 2020 began, in Unix seconds, so
/// Slint's 32-bit integers hold them for decades.
const ACTIVITY_EPOCH: u64 = 1_577_836_800;

/// Now on ActivityClock.
fn activity_now() -> i32 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i32::try_from(now.saturating_sub(ACTIVITY_EPOCH)).unwrap_or(i32::MAX)
}

/// Someone's activities as their profile's cards show them.
pub(super) fn activity_rows(activities: &yapfast_core::chat::Activities) -> ModelRc<ActivityRow> {
    if activities.is_empty() {
        return ModelRc::default();
    }
    #[cfg(feature = "discord")]
    let rows: Vec<ActivityRow> = activities.iter().map(activity_row).collect();
    #[cfg(not(feature = "discord"))]
    let rows: Vec<ActivityRow> = Vec::new();
    ModelRc::new(VecModel::from(rows))
}

#[cfg(feature = "discord")]
fn parse_clock_seconds(text: &str) -> Option<i32> {
    let token = text
        .split(|c: char| !c.is_ascii_digit() && c != ':')
        .find(|part| part.contains(':'))?;
    let mut parts = token.split(':');
    let first = parts.next()?.parse::<i32>().ok()?;
    let second = parts.next()?.parse::<i32>().ok()?;
    match parts.next() {
        None => Some(first.saturating_mul(60).saturating_add(second)),
        Some(third) => {
            let third = third.parse::<i32>().ok()?;
            Some(
                first
                    .saturating_mul(3600)
                    .saturating_add(second.saturating_mul(60))
                    .saturating_add(third),
            )
        }
    }
}

#[cfg(feature = "discord")]
pub(super) fn parse_paused_state(state: Option<&str>) -> Option<i32> {
    let state = state?.trim();
    if state == "Paused" || state == "На паузе" {
        return Some(0);
    }
    if let Some(rest) = state
        .strip_prefix("Paused on ")
        .or_else(|| state.strip_prefix("Paused at "))
        .or_else(|| state.strip_prefix("На паузе · "))
        .or_else(|| state.strip_prefix("На паузе "))
    {
        return Some(parse_clock_seconds(rest).unwrap_or(0));
    }
    None
}

#[cfg(feature = "discord")]
pub(super) fn format_paused_label(position_ms: u64, duration_ms: u64) -> String {
    if position_ms == 0 && duration_ms == 0 {
        return super::i18n::tr("Paused", "На паузе").to_owned();
    }
    let clamped = if duration_ms > 0 {
        position_ms.min(duration_ms)
    } else {
        position_ms
    };
    let secs = clamped / 1000;
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    let seconds = secs % 60;
    let prefix = super::i18n::tr("Paused on", "На паузе");
    if hours > 0 {
        format!("{prefix} {hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{prefix} {minutes}:{seconds:02}")
    }
}

#[cfg(feature = "discord")]
fn localize_paused_state(state: String) -> String {
    if !super::i18n::is_ru() {
        return state;
    }
    if state == "Paused" {
        "На паузе".to_owned()
    } else if let Some(rest) = state
        .strip_prefix("Paused on ")
        .or_else(|| state.strip_prefix("Paused at "))
    {
        format!("На паузе {rest}")
    } else {
        state
    }
}

#[cfg(feature = "discord")]
fn localized_activity_heading(activity: &yapfast_core::chat::Activity) -> String {
    use yapfast_core::chat::ActivityKind;
    if !super::i18n::is_ru() {
        return match activity.kind {
            ActivityKind::Playing => "Playing".to_owned(),
            ActivityKind::Streaming => "Streaming".to_owned(),
            ActivityKind::Listening => format!("Listening to {}", activity.name),
            ActivityKind::Watching => "Watching".to_owned(),
            ActivityKind::Competing => "Competing in".to_owned(),
            ActivityKind::Hang => "Hanging out".to_owned(),
        };
    }
    match activity.kind {
        ActivityKind::Playing => "Играет".to_owned(),
        ActivityKind::Streaming => "Стримит".to_owned(),
        ActivityKind::Listening => format!("Слушает {}", activity.name),
        ActivityKind::Watching => "Смотрит".to_owned(),
        ActivityKind::Competing => "Соревнуется".to_owned(),
        ActivityKind::Hang => "В тусовке".to_owned(),
    }
}

#[cfg(feature = "discord")]
pub(super) fn activity_row(activity: &yapfast_core::chat::Activity) -> ActivityRow {
    let seconds = |ms: Option<u64>| {
        ms.map_or(0, |ms| {
            i32::try_from((ms / 1000).saturating_sub(ACTIVITY_EPOCH)).unwrap_or(0)
        })
    };
    let text = |text: &Option<Box<str>>| SharedString::from(text.as_deref().unwrap_or_default());
    // A Hang status's emoji goes before its words, as a status's does.
    let name = match &activity.emoji {
        Some(emoji) => format!("{emoji} {}", activity.name),
        None => activity.name.to_string(),
    };
    let (name_emoji, name) = yapfast_core::discord::status_parts(&name);
    let of_word = super::i18n::tr("of", "из");
    let paused_secs = if activity.kind == yapfast_core::chat::ActivityKind::Listening {
        parse_paused_state(activity.state.as_deref())
    } else {
        None
    };
    let state = localize_paused_state(match (&activity.state, activity.party) {
        (Some(state), Some((size, most))) => format!("{state} ({size} {of_word} {most})"),
        (None, Some((size, most))) => format!("{size} {of_word} {most}"),
        (state, None) => state.as_deref().unwrap_or_default().to_owned(),
    });
    // Spotify's card is titled by the song, then by whom and on which album.
    let (name, details, state) = if activity.spotify() {
        let after = |word: &str, text: &Option<Box<str>>| {
            text.as_deref()
                .map_or(String::new(), |text| format!("{word} {text}"))
        };
        (
            activity.details.as_deref().unwrap_or(name).to_owned(),
            if paused_secs.is_some() {
                state
            } else {
                after(super::i18n::tr("by", "от"), &activity.state)
            },
            if paused_secs.is_some() {
                String::new()
            } else {
                after(super::i18n::tr("on", "из"), &activity.large_text)
            },
        )
    } else if activity.kind == yapfast_core::chat::ActivityKind::Listening
        && (activity.name.eq_ignore_ascii_case("SoundCloud") || paused_secs.is_some())
        && activity
            .details
            .as_deref()
            .is_some_and(|details| !details.is_empty())
    {
        (
            activity.details.as_deref().unwrap_or_default().to_owned(),
            state,
            String::new(),
        )
    } else {
        (
            name.to_owned(),
            activity.details.as_deref().unwrap_or_default().to_owned(),
            state,
        )
    };
    ActivityRow {
        heading: localized_activity_heading(activity).into(),
        name: name.into(),
        name_emoji: name_emoji.unwrap_or_default().into(),
        details: details.into(),
        state: state.into(),
        large_url: text(&activity.large_image),
        large_text: text(&activity.large_text),
        small_url: text(&activity.small_image),
        small_text: text(&activity.small_text),
        media: activity.kind == yapfast_core::chat::ActivityKind::Listening,
        paused: paused_secs.is_some(),
        paused_position: paused_secs.unwrap_or(0),
        start: if paused_secs.is_some() {
            0
        } else {
            seconds(activity.start)
        },
        end: if paused_secs.is_some() {
            0
        } else {
            seconds(activity.end)
        },
        url: text(&activity.url),
        link: text(&activity.link),
        ..Default::default()
    }
}

/// Whether a line under a name only says what one of the activities does.
pub(super) fn names_an_activity(line: &str, activities: &yapfast_core::chat::Activities) -> bool {
    #[cfg(feature = "discord")]
    return activities
        .iter()
        .any(|activity| activity.line().as_deref() == Some(line));
    #[cfg(not(feature = "discord"))]
    {
        let _ = (line, activities);
        false
    }
}

impl Adapter {
    /// Keeps ActivityClock current, once a second, while a profile on
    /// screen times an activity, and leaves it be otherwise.
    pub(super) fn tick_activities(&mut self, window: &YapfastWindow) {
        let timed = |data: ProfileData| {
            data.activities
                .iter()
                .any(|row| row.start > 0 || row.end > 0)
        };
        let preview_timed = window.get_settings_open() && window.get_settings_section() == 8 && {
            let row = window.get_game_activity_preview();
            window.get_has_game_activity_preview() && !row.paused && (row.start > 0 || row.end > 0)
        };
        let shown = preview_timed
            || (window.get_profile_editor_open()
                && window
                    .get_profile_editor_activity()
                    .iter()
                    .any(|row| !row.paused && (row.start > 0 || row.end > 0)))
            || (self.app.state.profile.is_some() && timed(window.get_profile()))
            || (self.app.state.panel_profile.is_some() && timed(window.get_panel_profile()));
        if !shown || super::SURFACE_PAUSED.get() {
            self.activity_clock.stop();
            return;
        }
        if self.activity_clock.running() {
            return;
        }
        window.global::<ActivityClock>().set_now(activity_now());
        let window = window.as_weak();
        self.activity_clock.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(1),
            move || {
                if let Some(window) = window.upgrade() {
                    window.global::<ActivityClock>().set_now(activity_now());
                }
            },
        );
    }
}

/// The picker's key for the custom status's emoji: the emoji, or `name:id`.
pub(super) fn status_key(status: &yapfast_core::chat::CustomStatus) -> Option<String> {
    match (&status.emoji, &status.emoji_id) {
        (Some(name), Some(id)) => Some(format!("{name}:{id}")),
        (Some(emoji), None) => Some(emoji.clone()),
        _ => None,
    }
}

/// Role rows, each holding a list of its own, compared as `same_list` does.
pub(super) fn same_role_rows(
    old: &ModelRc<ProfileRoleRow>,
    new: ModelRc<ProfileRoleRow>,
) -> ModelRc<ProfileRoleRow> {
    let rows: Vec<ProfileRoleRow> = new
        .iter()
        .enumerate()
        .map(|(index, row)| match old.row_data(index) {
            Some(shown) => ProfileRoleRow {
                roles: same_list(&shown.roles, row.roles),
            },
            None => row,
        })
        .collect();
    same_list(old, ModelRc::new(VecModel::from(rows)))
}

/// The layers of a profile frame, the back ones first, as the card draws them.
fn frame_rows(frame: &[yapfast_core::chat::ProfileFrameLayer]) -> ModelRc<ProfileFrameRow> {
    if frame.is_empty() {
        return ModelRc::default();
    }
    ModelRc::new(VecModel::from(
        frame
            .iter()
            .map(|layer| ProfileFrameRow {
                url: layer.src.as_str().into(),
                kind: layer.kind.as_str().into(),
                anchor: layer.anchor.as_str().into(),
                front: layer.front,
            })
            .collect::<Vec<_>>(),
    ))
}

/// The profile to show in place of `shown`, keeping its lists where they're
/// the same; none when nothing changed.
pub(super) fn changed_profile(shown: &ProfileData, mut data: ProfileData) -> Option<ProfileData> {
    data.servers = same_list(&shown.servers, data.servers);
    data.friends = same_list(&shown.friends, data.friends);
    data.activities = same_list(&shown.activities, data.activities);
    data.effect_layers = same_list(&shown.effect_layers, data.effect_layers);
    data.frame = same_list(&shown.frame, data.frame);
    data.badges = same_list(&shown.badges, data.badges);
    data.connections = same_list(&shown.connections, data.connections);
    data.recent = same_list(&shown.recent, data.recent);
    data.widgets = same_widget_rows(&shown.widgets, data.widgets);
    data.wishlist = same_list(&shown.wishlist, data.wishlist);
    data.role_rows = same_role_rows(&shown.role_rows, data.role_rows);
    data.role_rows_large = same_role_rows(&shown.role_rows_large, data.role_rows_large);
    (*shown != data).then_some(data)
}

/// A Discord board as its tab shows it.
fn widget_rows(widgets: &[yapfast_core::chat::ProfileWidget]) -> ModelRc<ProfileWidgetRow> {
    let rows: Vec<ProfileWidgetRow> = widgets
        .iter()
        .map(|widget| ProfileWidgetRow {
            title: widget.title.as_str().into(),
            elsewhere: !widget.lists_games,
            games: ModelRc::new(VecModel::from(
                widget
                    .games
                    .iter()
                    .map(|game| ProfileGameRow {
                        name: game.name.as_str().into(),
                        initial: initial(&game.name),
                        icon: game.icon.as_deref().unwrap_or_default().into(),
                        comment: game.comment.as_deref().unwrap_or_default().into(),
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// A Discord wishlist as its tab shows it: its items, and a line about it. An
/// empty list has no line, as the tab says that itself.
fn wishlist_rows(
    profile: &yapfast_core::chat::Profile,
) -> (ModelRc<ProfileWishlistRow>, &'static str) {
    use yapfast_core::chat::Wishlist;
    let private = profile
        .wishlist_place
        .as_ref()
        .is_some_and(|place| place.private);
    match &profile.wishlist {
        Wishlist::Unasked | Wishlist::Loading => (
            ModelRc::default(),
            super::i18n::tr("Loading the wishlist...", "Загрузка списка желаемого..."),
        ),
        Wishlist::Hidden => (
            ModelRc::default(),
            super::i18n::tr("This wishlist is private.", "Этот список желаемого скрыт."),
        ),
        Wishlist::Failed => (
            ModelRc::default(),
            super::i18n::tr(
                "Couldn't load the wishlist.",
                "Не удалось загрузить список желаемого.",
            ),
        ),
        Wishlist::Loaded(items) => {
            let rows: Vec<ProfileWishlistRow> = items
                .iter()
                .map(|item| ProfileWishlistRow {
                    name: item.name.as_str().into(),
                    initial: initial(&item.name),
                    url: item.picture.as_deref().unwrap_or_default().into(),
                })
                .collect();
            let note = if private && !rows.is_empty() {
                super::i18n::tr(
                    "Your wishlist is private: only you can see it.",
                    "Ваш список желаемого скрыт: его видите только вы.",
                )
            } else {
                ""
            };
            (ModelRc::new(VecModel::from(rows)), note)
        }
    }
}

/// Board rows, each holding a list of its own, compared as `same_list` does.
pub(super) fn same_widget_rows(
    old: &ModelRc<ProfileWidgetRow>,
    new: ModelRc<ProfileWidgetRow>,
) -> ModelRc<ProfileWidgetRow> {
    let rows: Vec<ProfileWidgetRow> = new
        .iter()
        .enumerate()
        .map(|(index, row)| match old.row_data(index) {
            Some(shown) => ProfileWidgetRow {
                games: same_list(&shown.games, row.games.clone()),
                ..row
            },
            None => row,
        })
        .collect();
    same_list(old, ModelRc::new(VecModel::from(rows)))
}

/// How long ago a time in Unix milliseconds was, as the Activity tab says it.
fn time_ago(at: u64) -> String {
    let minutes = yapfast_core::clock::now_ms().saturating_sub(at) / 60_000;
    if super::i18n::is_ru() {
        match minutes {
            0 => "Только что".to_owned(),
            1..60 => format!("{minutes} мин назад"),
            60..1440 => format!("{} ч назад", minutes / 60),
            _ => format!("{} дн назад", minutes / 1440),
        }
    } else {
        match minutes {
            0 => "Just now".to_owned(),
            1..60 => format!("{minutes}m ago"),
            60..1440 => format!("{}h ago", minutes / 60),
            _ => format!("{}d ago", minutes / 1440),
        }
    }
}

/// A profile effect's layers as the card plays them, in the order they lie.
fn effect_layers(effect: &yapfast_core::chat::ProfileEffect) -> Vec<EffectLayer> {
    let millis = |time: u32| i32::try_from(time).unwrap_or(i32::MAX);
    effect
        .layers
        .iter()
        .map(|layer| EffectLayer {
            url: layer.src.as_str().into(),
            x: layer.x,
            y: layer.y,
            start: millis(layer.start),
            duration: millis(layer.duration),
            looped: layer.looped,
            loop_delay: millis(layer.loop_delay),
        })
        .collect()
}

/// A profile as a card, the full profile or the DM panel shows it.
#[cfg(test)]
pub(super) fn profile_data(
    pictures: &mut HashMap<String, slint::Image>,
    state: &AppState,
    view: &ProfileView,
) -> ProfileData {
    profile_data_with_role_colors(pictures, state, view, true)
}

pub(super) fn profile_data_with_role_colors(
    pictures: &mut HashMap<String, slint::Image>,
    state: &AppState,
    view: &ProfileView,
    role_colors: bool,
) -> ProfileData {
    let profile = &view.profile;
    // Emoji in the bio whose pictures are here become glyphs now, so the
    // bio below can show them.
    crate::custom_emoji::add(profile.bio_emoji.iter().filter_map(|emoji| {
        Some((
            emoji.id.as_str(),
            state.pictures.get(&emoji.picture)?.as_ref(),
        ))
    }));
    // The profile keeps the status's own line breaks. A line that only
    // names an activity goes, as its card says more.
    let (activity_emoji, activity) = profile
        .activity
        .as_deref()
        .filter(|line| !names_an_activity(line, &profile.activities))
        .map_or((None, ""), yapfast_core::discord::status_parts);
    let cosmetics = state.cosmetics;
    let effect = cosmetics.effect(profile.effect.as_deref()).and_then(|sku| {
        state
            .profile_effects
            .iter()
            .find(|effect| effect.sku == sku)
    });
    let avatar = cached_picture(pictures, state, profile.avatar.as_deref());
    let banner = cached_picture(pictures, state, profile.banner.as_deref());
    // Matrix IDs start with `@`; Discord user ids are numbers.
    let discord = !profile.id.is_empty() && !profile.id.starts_with('@');
    // This account's own profile lists all its friends and servers, not the
    // ones it shares with anyone, so its card names them without "mutual".
    let own = discord && state.relation(&profile.id) == Relation::Me;
    let (wishlist, wishlist_note) = wishlist_rows(profile);
    // With no banner, accent colour or theme, Discord tints the banner area
    // with the avatar's dominant colour.
    let accent = profile.accent.or_else(|| {
        (profile.banner.is_none() && profile.theme.is_none())
            .then(|| avatar_color(profile.avatar.as_deref(), &avatar))
            .flatten()
    });
    ProfileData {
        effect_layers: ModelRc::new(VecModel::from(
            effect.map_or_else(Vec::new, |effect| effect_layers(effect)),
        )),
        effect_still: effect
            .and_then(|effect| effect.still.as_deref())
            .unwrap_or_default()
            .into(),
        effect_end: effect.map_or(0, |effect| effect_end_ms(&effect.layers)),
        effect_loops: effect.is_some_and(|effect| effect.layers.iter().any(|layer| layer.looped)),
        theme_primary: role_color(profile.theme.map(|theme| theme[0])),
        theme_secondary: role_color(profile.theme.map(|theme| theme[1])),
        has_theme: profile.theme.is_some(),
        id: profile.id.clone().into(),
        name: profile.name.clone().into(),
        name_color: role_color(
            view.role_color
                .filter(|_| role_colors && view.server_context),
        ),
        name_has_color: role_colors && view.server_context && view.role_color.is_some(),
        initial: initial(&profile.name),
        tint: tint(&profile.name),
        picture: avatar.clone(),
        decoration_url: cosmetics
            .decoration(profile.decoration.as_deref())
            .unwrap_or_default()
            .into(),
        name_style: super::name_style::row(
            cosmetics.style(profile.style.as_deref()),
            &profile.name,
        ),
        handle: profile.handle.as_str().into(),
        pronouns: profile.pronouns.as_str().into(),
        tag: tag_text(cosmetics.tag(profile.tag.as_ref())),
        tag_badge: tag_badge(cosmetics.tag(profile.tag.as_ref())),
        banner: banner.clone(),
        accent: role_color(accent),
        has_accent: accent.is_some(),
        presence: presence_name(profile.presence).into(),
        activity: activity.into(),
        activity_emoji: activity_emoji.unwrap_or_default().into(),
        activities: activity_rows(&profile.activities),
        badges: ModelRc::new(VecModel::from(
            profile
                .badges
                .iter()
                .map(|badge| ProfileBadgeRow {
                    icon: badge.icon.as_str().into(),
                    description: badge.description.as_str().into(),
                    link: badge.link.as_deref().unwrap_or_default().into(),
                    kind: badge
                        .level
                        .as_ref()
                        .and_then(|l| l.kind.as_deref())
                        .unwrap_or_default()
                        .into(),
                    title: badge
                        .level
                        .as_ref()
                        .map(|l| l.title.as_str())
                        .unwrap_or_default()
                        .into(),
                    progress: badge
                        .level
                        .as_ref()
                        .map(|l| l.progress.as_str())
                        .unwrap_or_default()
                        .into(),
                    picture: badge
                        .level
                        .as_ref()
                        .map(|l| l.picture.as_str())
                        .unwrap_or_default()
                        .into(),
                })
                .collect::<Vec<_>>(),
        )),
        bio: markdown(&bio_with_emoji(&profile.bio, &profile.bio_emoji)),
        has_bio: !profile.bio.trim().is_empty(),
        role_rows: role_rows(&profile.roles, PROFILE_CARD_WIDTH),
        role_rows_large: role_rows(&profile.roles, PROFILE_LARGE_WIDTH),
        created: profile.created.clone().unwrap_or_default().into(),
        joined: profile.joined.clone().unwrap_or_default().into(),
        servers: ModelRc::new(VecModel::from(
            profile
                .servers
                .iter()
                .map(|server| ProfileServerRow {
                    id: server.id.as_str().into(),
                    name: server.name.as_str().into(),
                    initial: initial(&server.name),
                    picture: cached_picture(pictures, state, server.icon.as_deref()),
                    banner: cached_picture(pictures, state, server.banner.as_deref()),
                    members: server
                        .members
                        .map(|count| count_of(count, "member", "members"))
                        .unwrap_or_default()
                        .into(),
                    channels: count_of(server.channels as u64, "channel", "channels").into(),
                    nick: server.nick.as_deref().unwrap_or_default().into(),
                })
                .collect::<Vec<_>>(),
        )),
        friends: ModelRc::new(VecModel::from(
            profile
                .friends
                .iter()
                .map(|friend| {
                    let known = state.friends.iter().find(|known| known.id == friend.id);
                    ProfileFriendRow {
                        id: friend.id.as_str().into(),
                        name: friend.name.as_str().into(),
                        initial: initial(&friend.name),
                        tint: tint(&friend.id),
                        picture: cached_picture(pictures, state, friend.avatar.as_deref()),
                        presence: presence_name(Some(
                            known
                                .and_then(|known| known.presence)
                                .unwrap_or(Presence::Offline),
                        ))
                        .into(),
                    }
                })
                .collect::<Vec<_>>(),
        )),
        note: if view.loading && !view.kept {
            super::i18n::tr("Loading the profile...", "Загрузка профиля...").into()
        } else {
            view.note.clone().unwrap_or_default().into()
        },
        // Matrix IDs start with `@`; Discord user ids are numbers.
        friend: if profile.id.starts_with('@') || state.is_blocked(&profile.id) {
            0
        } else {
            match state.relation(&profile.id) {
                Relation::Friend => 4,
                relation => friend_offer(relation),
            }
        },
        connections: ModelRc::new(VecModel::from(
            profile
                .connections
                .iter()
                .map(|connection| {
                    let (service_kind, service_label) = connection_service(&connection.kind);
                    let since = connection.since.as_deref().unwrap_or_default();
                    let tip = if since.is_empty() {
                        service_label.clone()
                    } else {
                        format!("{service_label} · {since}")
                    };
                    ProfileConnectionRow {
                        kind: connection.kind.as_str().into(),
                        service_kind,
                        service_label: service_label.into(),
                        tip: tip.into(),
                        name: connection.name.as_str().into(),
                        url: connection.url.as_deref().unwrap_or_default().into(),
                        since: since.into(),
                        verified: connection.verified,
                    }
                })
                .collect::<Vec<_>>(),
        )),
        widgets: widget_rows(&profile.widgets),
        board_note: if profile.board_asked && !profile.board_named {
            super::i18n::tr("Loading the board...", "Загрузка панели...").into()
        } else {
            Default::default()
        },
        wishlist,
        wishlist_note: wishlist_note.into(),
        recent: ModelRc::new(VecModel::from(
            profile
                .recent
                .iter()
                .map(|entry| ProfileRecentRow {
                    title: entry.title.as_str().into(),
                    subtitle: entry.subtitle.as_str().into(),
                    url: entry.picture.as_deref().unwrap_or_default().into(),
                    initial: initial(&entry.title),
                    music: entry.music,
                    when: entry.at.map(time_ago).unwrap_or_default().into(),
                })
                .collect::<Vec<_>>(),
        )),
        // The client's list of tabs: the Board for one's own or with widgets,
        // and the Wishlist for one's own or a public one from a friend or
        // someone in a shared server.
        board_tab: discord && (own || !profile.widgets.is_empty()),
        wishlist_tab: discord
            && (own
                || (profile
                    .wishlist_place
                    .as_ref()
                    .is_some_and(|place| !place.private)
                    && (state.relation(&profile.id) == Relation::Friend
                        || !profile.servers.is_empty()))),
        own,
        blocked: discord && state.is_blocked(&profile.id),
        frame: frame_rows(
            cosmetics
                .frame(Some(&profile.frame))
                .map_or(&[][..], |frame| &frame[..]),
        ),
        banner_moving: profile
            .banner
            .as_deref()
            .and_then(yapfast_core::chat::moving_banner)
            .unwrap_or_default()
            .into(),
        mutual_friends_text: mutual_count(profile.friends.len(), "friend", !own).into(),
        mutual_servers_text: mutual_count(profile.servers.len(), "server", !own).into(),
        note_text: profile.note.as_str().into(),
        note_editable: !profile.id.starts_with('@') && !own,
        can_message: state
            .person_choices(&profile.id)
            .contains(&MenuChoice::Message),
        // Discord's card names them as the profile does.
        message_hint: if state
            .person_choices(&profile.id)
            .contains(&MenuChoice::Message)
        {
            format!("Message @{}", profile.name).into()
        } else {
            Default::default()
        },
    }
}

pub(super) fn presence_name(presence: Option<Presence>) -> &'static str {
    match presence {
        Some(Presence::Online) => "online",
        Some(Presence::Mobile) => "mobile",
        Some(Presence::Idle) => "idle",
        Some(Presence::DoNotDisturb) => "dnd",
        Some(Presence::Offline) => "offline",
        None => "",
    }
}

/// Roles as chips, a row at a time. Slint has no wrapping layout, so chips
/// are measured roughly: Atkinson Hyperlegible Next Medium at 13px averages
/// under 7px a letter, as Satoshi Medium does.
pub(super) fn role_rows(roles: &[ProfileRole], width: f32) -> ModelRc<ProfileRoleRow> {
    const GAP: f32 = 4.;
    // Padding, the colour dot and the space after it.
    const CHROME: f32 = 8. + 10. + 6. + 8.;
    let mut rows: Vec<Vec<yapfast_ui::ProfileRole>> = Vec::new();
    let mut used = width;
    for role in roles {
        let chip = CHROME + 7. * role.name.chars().count() as f32;
        if used + GAP + chip > width || rows.is_empty() {
            rows.push(Vec::new());
            used = chip;
        } else {
            used += GAP + chip;
        }
        if let Some(row) = rows.last_mut() {
            row.push(yapfast_ui::ProfileRole {
                name: role.name.clone().into(),
                color: role_color(role.color),
                has_color: role.color.is_some(),
            });
        }
    }
    ModelRc::new(VecModel::from(
        rows.into_iter()
            .map(|roles| ProfileRoleRow {
                roles: ModelRc::new(VecModel::from(roles)),
            })
            .collect::<Vec<_>>(),
    ))
}

/// How many avatars' colours are kept before they're worked out afresh.
const AVATAR_COLORS: usize = 128;

thread_local! {
    /// [`dominant_color`] of the avatars profiles have shown, by address:
    /// `profile_data` runs on every refresh with a profile open.
    static AVATAR_COLOR: RefCell<HashMap<String, u32>> = RefCell::default();
}

/// Extracts the preferred solid colour from a Discord profile:
/// Nitro profile primary theme colour, else explicit banner/accent colour,
/// else the dominant colour of a cached banner image.
fn profile_tile_color(
    state: &AppState,
    pictures: &mut HashMap<String, slint::Image>,
    profile: &yapfast_core::chat::Profile,
) -> Option<u32> {
    profile
        .theme
        .map(|theme| theme[0])
        .or(profile.accent)
        .or_else(|| {
            let url = profile.banner.as_deref()?;
            let banner = cached_picture(pictures, state, Some(url));
            avatar_color(Some(url), &banner)
        })
}

/// Resolves the voice stage tile background colour for a call participant,
/// matching Discord's call tiles: Nitro profile primary theme / banner accent
/// colour when known, else the dominant colour of the participant's avatar.
pub(super) fn voice_tile_color(
    state: &AppState,
    pictures: &mut HashMap<String, slint::Image>,
    person: &yapfast_core::voice::Participant,
    avatar: &slint::Image,
) -> Option<u32> {
    voice_person_tile_color(
        state,
        pictures,
        &person.id,
        person.local,
        person.avatar.as_deref(),
        avatar,
    )
}

/// Resolves the participant tile background color for either a live call
/// participant or a pre-join `CallInvite` person (`VoicePerson`).
pub(super) fn voice_person_tile_color(
    state: &AppState,
    pictures: &mut HashMap<String, slint::Image>,
    person_id: &str,
    local: bool,
    avatar_url: Option<&str>,
    avatar: &slint::Image,
) -> Option<u32> {
    if local
        && let Some(profile) = state.account_profile.as_deref()
        && let Some(color) = profile_tile_color(state, pictures, profile)
    {
        return Some(color);
    }
    for view in [&state.profile, &state.panel_profile].into_iter().flatten() {
        if view.profile.id == person_id
            && let Some(color) = profile_tile_color(state, pictures, &view.profile)
        {
            return Some(color);
        }
    }
    if let Some(&color) = state.profile_tile_colors.get(person_id) {
        return Some(color);
    }
    avatar_color(avatar_url, avatar)
}

/// [`dominant_color`] of the avatar at `url`, worked out once it has arrived.
pub(super) fn avatar_color(url: Option<&str>, avatar: &slint::Image) -> Option<u32> {
    let url = url?;
    AVATAR_COLOR.with_borrow_mut(|colors| {
        if let Some(color) = colors.get(url) {
            return Some(*color);
        }
        let color = dominant_color(avatar)?;
        if colors.len() >= AVATAR_COLORS {
            colors.clear();
        }
        colors.insert(url.to_owned(), color);
        Some(color)
    })
}

/// The colour that stands out most in a picture, as 0xRRGGBB: the average of
/// its opaque pixels, each counted by how saturated it is, so a vivid avatar
/// on a grey background gives its vivid colour. A grey picture gives its
/// plain average. None while the picture is empty or not a pixel buffer.
pub(super) fn dominant_color(picture: &slint::Image) -> Option<u32> {
    let pixels = picture.to_rgba8()?;
    // About 1000 samples are enough for an average.
    let step = (pixels.as_slice().len() / 1024).max(1);
    let (mut total, mut sum, mut count) = (0.0f64, [0.0f64; 3], 0.0f64);
    for pixel in pixels.as_slice().iter().step_by(step) {
        if pixel.a < 128 {
            continue;
        }
        let channels = [f64::from(pixel.r), f64::from(pixel.g), f64::from(pixel.b)];
        let high = channels.iter().copied().fold(0.0, f64::max);
        let low = channels.iter().copied().fold(255.0, f64::min);
        // Saturation, with a floor so that grey pictures still average.
        let weight = (high - low) / 255.0 + 0.02;
        for (at, channel) in channels.iter().enumerate() {
            sum[at] += channel * weight;
        }
        total += weight;
        count += 1.0;
    }
    if count == 0.0 {
        return None;
    }
    let mut color = 0u32;
    for sum in sum {
        color = (color << 8) | (sum / total).round().clamp(0.0, 255.0) as u32;
    }
    Some(color)
}

/// A server tag's letters for Slint, or nothing for one who wears none.
pub(super) fn tag_text(tag: Option<&yapfast_core::chat::ServerTag>) -> slint::SharedString {
    tag.map_or_else(Default::default, |tag| (&*tag.text).into())
}

/// The address of a server tag's badge for Slint, or nothing without one.
pub(super) fn tag_badge(tag: Option<&yapfast_core::chat::ServerTag>) -> slint::SharedString {
    tag.and_then(|tag| tag.badge.as_deref())
        .unwrap_or_default()
        .into()
}

/// A Discord role's RGB colour for Slint.
pub(super) fn role_color(rgb: Option<u32>) -> slint::Color {
    rgb.map_or_else(slint::Color::default, |rgb| {
        slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
    })
}

/// Maps a Discord connected-account `type` to a compact icon id for Slint and a
/// display label for tooltips and accessibility.
pub(super) fn connection_service(kind: &str) -> (i32, String) {
    let lower = kind.trim().to_ascii_lowercase();
    let known = match lower.as_str() {
        "steam" => Some((1, "Steam")),
        "spotify" => Some((2, "Spotify")),
        "youtube" => Some((3, "YouTube")),
        "twitch" => Some((4, "Twitch")),
        "github" => Some((5, "GitHub")),
        "twitter" | "x" => Some((6, "X")),
        "reddit" => Some((7, "Reddit")),
        "tiktok" => Some((8, "TikTok")),
        "instagram" => Some((9, "Instagram")),
        "facebook" => Some((10, "Facebook")),
        "xbox" => Some((11, "Xbox")),
        "playstation" => Some((12, "PlayStation")),
        "battlenet" => Some((13, "Battle.net")),
        "epicgames" => Some((14, "Epic Games")),
        "riotgames" => Some((15, "Riot Games")),
        "leagueoflegends" => Some((16, "League of Legends")),
        "soundcloud" => Some((17, "SoundCloud")),
        "bluesky" => Some((18, "Bluesky")),
        "roblox" => Some((19, "Roblox")),
        "bungie" => Some((20, "Bungie")),
        "crunchyroll" => Some((21, "Crunchyroll")),
        "paypal" => Some((22, "PayPal")),
        "ebay" => Some((23, "eBay")),
        "domain" => Some((24, super::i18n::tr("Website", "Сайт"))),
        _ => None,
    };
    if let Some((code, label)) = known {
        return (code, label.to_owned());
    }
    let fallback = if lower.is_empty() {
        super::i18n::tr("Link", "Ссылка").to_owned()
    } else {
        let mut chars = lower.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => lower,
        }
    };
    (0, fallback)
}

fn effect_end_ms(layers: &[yapfast_core::chat::EffectLayer]) -> i32 {
    layers
        .iter()
        .map(|layer| layer.start.saturating_add(layer.duration))
        .max()
        .map_or(0, |end| i32::try_from(end).unwrap_or(i32::MAX))
}

#[cfg(test)]
mod effect_tests {
    use super::*;

    #[test]
    fn effect_end_ms_saturates_without_overflow() {
        let layers = vec![yapfast_core::chat::EffectLayer {
            src: String::new(),
            x: 0,
            y: 0,
            start: u32::MAX - 10,
            duration: 100,
            looped: false,
            loop_delay: 0,
        }];
        assert_eq!(effect_end_ms(&layers), i32::MAX);
    }
}
