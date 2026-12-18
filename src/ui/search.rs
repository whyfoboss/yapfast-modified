//! Search filter dropdown suggestions and message search helpers.

use chrono::Local;
use slint::SharedString;
use std::collections::{HashMap, HashSet};
#[cfg(feature = "discord")]
use yapfast_core::yapfast_discord::ready::{self, PRIVATE};
use yapfast_core::{
    application::AppState,
    chat::{SearchUserBinding, SearchUserFilter},
    discord,
};
#[cfg(not(feature = "discord"))]
const PRIVATE: &str = "@me";
use yapfast_ui::SearchFilterItem;

use super::{cached_picture, initial, role_color, tint};

fn categories() -> [(&'static str, &'static str); 8] {
    [
        ("from:", super::i18n::tr("user", "пользователь")),
        ("mentions:", super::i18n::tr("user", "пользователь")),
        (
            "has:",
            super::i18n::tr("link, embed, or file", "ссылка, вложение или файл"),
        ),
        (
            "before:",
            super::i18n::tr("date (YYYY-MM-DD)", "дата (ГГГГ-ММ-ДД)"),
        ),
        (
            "during:",
            super::i18n::tr("date (YYYY-MM-DD)", "дата (ГГГГ-ММ-ДД)"),
        ),
        (
            "after:",
            super::i18n::tr("date (YYYY-MM-DD)", "дата (ГГГГ-ММ-ДД)"),
        ),
        ("in:", super::i18n::tr("channel", "канал")),
        (
            "pinned:",
            super::i18n::tr("true or false", "true или false"),
        ),
    ]
}

fn has_options() -> [(&'static str, &'static str); 9] {
    [
        (
            "image",
            super::i18n::tr("Messages with images", "Сообщения с изображениями"),
        ),
        (
            "file",
            super::i18n::tr("Messages with file attachments", "Сообщения с файлами"),
        ),
        (
            "link",
            super::i18n::tr("Messages with links", "Сообщения со ссылками"),
        ),
        (
            "video",
            super::i18n::tr("Messages with video", "Сообщения с видео"),
        ),
        (
            "sound",
            super::i18n::tr("Messages with audio files", "Сообщения с аудио"),
        ),
        (
            "embed",
            super::i18n::tr("Messages with embeds", "Сообщения со вставками"),
        ),
        (
            "poll",
            super::i18n::tr("Messages with polls", "Сообщения с опросами"),
        ),
        (
            "sticker",
            super::i18n::tr("Messages with stickers", "Сообщения со стикерами"),
        ),
        (
            "forward",
            super::i18n::tr("Forwarded messages", "Пересланные сообщения"),
        ),
    ]
}

struct UserCandidate {
    id: String,
    name: String,
    username: Option<String>,
    avatar: Option<String>,
    color: Option<u32>,
    external: bool,
    friend: bool,
}

enum SearchScope<'a> {
    Server(&'a str),
    GroupDm(&'a yapfast_core::chat::ChatRoom),
    OneToOneDm(&'a yapfast_core::chat::ChatRoom),
    Unknown,
}

fn active_scope(state: &AppState) -> SearchScope<'_> {
    let Some(room) = state.conversation_that(|can| can.search) else {
        return SearchScope::Unknown;
    };
    if !room.direct
        && let Some((guild, _)) = discord::parse_room(&room.id)
    {
        return SearchScope::Server(guild);
    }
    if room.direct {
        if room.participants.len() > 2 || (room.person.is_none() && room.members > 2) {
            SearchScope::GroupDm(room)
        } else {
            SearchScope::OneToOneDm(room)
        }
    } else {
        SearchScope::Unknown
    }
}

fn canonical_key(key: &str) -> Option<&'static str> {
    #[cfg(feature = "discord")]
    {
        yapfast_core::yapfast_discord::search::canonical_filter_key(key)
    }
    #[cfg(not(feature = "discord"))]
    {
        match key.to_ascii_lowercase().as_str() {
            "from" => Some("from"),
            "mentions" => Some("mentions"),
            "has" => Some("has"),
            "before" => Some("before"),
            "during" => Some("during"),
            "after" => Some("after"),
            "in" => Some("in"),
            "pinned" => Some("pinned"),
            _ => None,
        }
    }
}

/// Converts a 0-based character offset into a valid UTF-8 byte index in `text`.
pub(super) fn char_offset_to_byte(text: &str, caret_chars: usize) -> usize {
    text.char_indices()
        .nth(caret_chars)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

/// Finds the active filter/query token byte span `(start, end)` enclosing `caret_chars`,
/// respecting quoted filter values such as `from:"Alice Smith"`.
/// Returns `None` when the caret sits on whitespace outside any token.
pub(super) fn active_token_span(text: &str, caret_chars: usize) -> Option<(usize, usize)> {
    if text.is_empty() {
        return None;
    }
    let caret = char_offset_to_byte(text, caret_chars);
    let mut in_quotes = false;
    let mut token_start: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if ch == '"' {
            if token_start.is_none() {
                token_start = Some(idx);
            }
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            if let Some(start) = token_start.take()
                && (start..=idx).contains(&caret)
            {
                return Some((start, idx));
            }
        } else if token_start.is_none() {
            token_start = Some(idx);
        }
    }
    token_start
        .filter(|&start| caret >= start)
        .map(|start| (start, text.len()))
}

/// Resolves the active `from:` / `от:` or `mentions:` / `упоминает:` query at `caret_chars`.
pub(super) fn active_person_filter_query_at(
    text: &str,
    caret_chars: usize,
) -> Option<(SearchUserFilter, &str)> {
    let (start, end) = active_token_span(text, caret_chars)?;
    let token = &text[start..end];
    let (key, value) = token.split_once(':')?;
    let filter = match canonical_key(key)? {
        "from" => SearchUserFilter::From,
        "mentions" => SearchUserFilter::Mentions,
        _ => return None,
    };
    let clean = value
        .trim_matches('"')
        .trim_start_matches('@')
        .trim_matches('"')
        .trim();
    Some((filter, clean))
}

/// Slint TextInput reports UTF-8 byte offsets, including on Windows.
pub(super) fn caret_chars(text: &str, byte: i32) -> usize {
    let end = text.floor_char_boundary(usize::try_from(byte).unwrap_or(text.len()));
    text[..end].chars().count()
}

/// Keeps only bound user IDs whose `from:` or `mentions:` token still exists verbatim
/// in `query`; editing or removing a token drops its stale ID binding immediately.
pub(super) fn prune_search_bindings(query: &str, bindings: &mut Vec<SearchUserBinding>) {
    if bindings.is_empty() {
        return;
    }
    #[cfg(feature = "discord")]
    if let Ok(parsed) = yapfast_core::yapfast_discord::search::Query::parse(query) {
        let has_term = |filter: SearchUserFilter, token: &str| {
            let needle = token.trim().trim_start_matches('@').to_lowercase();
            let list = match filter {
                SearchUserFilter::From => &parsed.from,
                SearchUserFilter::Mentions => &parsed.mentions,
            };
            list.iter()
                .any(|t| t.text.trim_start_matches('@').eq_ignore_ascii_case(&needle))
        };
        bindings.retain(|b| has_term(b.filter, &b.token));
        return;
    }
    let lower = query.to_lowercase();
    bindings.retain(|b| {
        let prefix = match b.filter {
            SearchUserFilter::From => "from:",
            SearchUserFilter::Mentions => "mentions:",
        };
        let norm = b.token.trim().trim_start_matches('@').to_lowercase();
        !norm.is_empty()
            && (lower.contains(&format!("{prefix}{norm}"))
                || lower.contains(&format!("{prefix}@{norm}"))
                || lower.contains(&format!("{prefix}\"{norm}\""))
                || lower.contains(&format!("{prefix}@\"{norm}\"")))
    });
}

/// Extracts the normalized value from a suggestion token such as `from:@alex.new ` -> `alex.new`.
pub(super) fn normalized_binding_token(token: &str, label: &str) -> String {
    let raw = token
        .split_once(':')
        .map_or(label, |(_, value)| value)
        .trim()
        .trim_matches('"')
        .trim_start_matches('@')
        .trim()
        .trim_matches('"')
        .trim();
    raw.to_lowercase()
}

fn fallback_avatar(state: &AppState, guild: Option<&str>, uid: &str) -> Option<String> {
    #[cfg(not(feature = "discord"))]
    let cached_avatar = {
        let _ = guild;
        None
    };
    #[cfg(feature = "discord")]
    let cached_avatar = state
        .discord_names
        .as_ref()
        .map(|names| names.read().avatar(guild, uid));
    #[cfg(feature = "discord")]
    if cached_avatar
        .as_ref()
        .is_some_and(|url| *url != ready::avatar(uid, None))
    {
        return cached_avatar;
    }
    if let Some(avatar) = state
        .friends
        .iter()
        .find(|f| f.id == uid)
        .and_then(|f| f.avatar.clone())
        .filter(|u| !u.is_empty())
    {
        return Some(avatar);
    }
    if let Some(avatar) = state
        .voice
        .participants
        .iter()
        .find(|p| p.id == uid || p.person == uid)
        .and_then(|p| p.avatar.clone())
        .filter(|u| !u.is_empty())
    {
        return Some(avatar);
    }
    state
        .messages
        .iter()
        .rev()
        .filter(|m| discord::sender_user(&m.sender) == Some(uid) || m.sender == uid)
        .find_map(|m| m.avatar.as_ref().filter(|url| !url.is_empty()))
        .cloned()
        .or(cached_avatar)
}

fn resolve_discord_user(
    state: &AppState,
    guild: Option<&str>,
    uid: &str,
) -> (String, Option<String>, Option<String>, Option<u32>) {
    #[cfg(not(feature = "discord"))]
    let _ = guild;
    if state.discord_user.as_deref() == Some(uid) {
        #[cfg(feature = "discord")]
        let (name, username, avatar) = (
            state
                .discord_names
                .as_ref()
                .and_then(|names| {
                    let n = names.read();
                    guild
                        .and_then(|g| n.name(g, uid).map(str::to_owned))
                        .or_else(|| n.user_name(uid).map(str::to_owned))
                })
                .or_else(|| state.account_name.clone())
                .unwrap_or_else(|| "You".to_owned()),
            state.account_username.clone().or_else(|| {
                state
                    .discord_names
                    .as_ref()
                    .and_then(|names| names.read().username(uid).map(str::to_owned))
            }),
            state
                .discord_names
                .as_ref()
                .map(|names| names.read().avatar(guild, uid))
                .filter(|u| !u.is_empty())
                .or_else(|| state.account_avatar.clone()),
        );
        #[cfg(not(feature = "discord"))]
        let (name, username, avatar) = (
            state
                .account_name
                .clone()
                .unwrap_or_else(|| "You".to_owned()),
            state.account_username.clone(),
            state.account_avatar.clone(),
        );
        let color = state
            .members
            .iter()
            .flatten()
            .flatten()
            .find(|m| m.id == uid)
            .and_then(|m| m.color);
        return (name, username, avatar, color);
    }

    if let Some(member) = state
        .members
        .iter()
        .flatten()
        .flatten()
        .chain(&state.found_members)
        .find(|m| m.id == uid)
    {
        let avatar = member
            .avatar
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| fallback_avatar(state, guild, uid));
        return (
            member.name.clone(),
            member.username.clone(),
            avatar,
            member.color,
        );
    }

    #[cfg(feature = "discord")]
    if let Some(names_lock) = &state.discord_names {
        let names = names_lock.read();
        let display = guild
            .and_then(|g| names.name(g, uid))
            .or_else(|| names.user_name(uid))
            .map(str::to_owned);
        let username = names.username(uid).map(str::to_owned);
        if display.is_some() || username.is_some() {
            let name = display.unwrap_or_else(|| username.clone().unwrap_or_default());
            drop(names);
            let avatar = fallback_avatar(state, guild, uid);
            return (name, username, avatar, None);
        }
    }

    if let Some(friend) = state.friends.iter().find(|f| f.id == uid) {
        let avatar = friend
            .avatar
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| fallback_avatar(state, guild, uid));
        return (friend.name.clone(), None, avatar, None);
    }

    (
        uid.to_owned(),
        None,
        fallback_avatar(state, guild, uid),
        None,
    )
}

fn collect_person_candidates(state: &AppState, filter_value: &str) -> Vec<UserCandidate> {
    let scope = active_scope(state);
    let guild = match scope {
        SearchScope::Server(g) => Some(g),
        _ => None,
    };
    let val_lower = filter_value.to_lowercase();
    let friend_ids: HashSet<&str> = state
        .friends
        .iter()
        .map(|f| f.id.as_str())
        .chain(state.discord_friends.iter().map(String::as_str))
        .collect();

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut local: Vec<UserCandidate> = Vec::new();

    let push_unique = |list: &mut Vec<UserCandidate>,
                       seen: &mut HashSet<String>,
                       id: String,
                       name: String,
                       username: Option<String>,
                       avatar: Option<String>,
                       color: Option<u32>,
                       external: bool| {
        if id.is_empty() || (name.is_empty() && username.is_none()) || !seen.insert(id.clone()) {
            return;
        }
        let friend = friend_ids.contains(id.as_str());
        list.push(UserCandidate {
            name: if name.is_empty() {
                username.clone().unwrap_or_default()
            } else {
                name
            },
            id,
            username,
            avatar,
            color,
            external,
            friend,
        });
    };

    match scope {
        SearchScope::GroupDm(room) => {
            if !room.participants.is_empty() {
                for uid in &room.participants {
                    let (name, username, avatar, color) =
                        resolve_discord_user(state, Some(PRIVATE), uid);
                    push_unique(
                        &mut local,
                        &mut seen_ids,
                        uid.clone(),
                        name,
                        username,
                        avatar,
                        color,
                        false,
                    );
                }
            } else {
                for uid in state.discord_user.iter().chain(room.person.iter()) {
                    let (name, username, avatar, color) =
                        resolve_discord_user(state, Some(PRIVATE), uid);
                    push_unique(
                        &mut local,
                        &mut seen_ids,
                        uid.clone(),
                        name,
                        username,
                        avatar,
                        color,
                        false,
                    );
                }
            }
        }
        SearchScope::OneToOneDm(room) => {
            for uid in room
                .participants
                .iter()
                .chain(state.discord_user.iter())
                .chain(room.person.iter())
            {
                let (name, username, avatar, color) =
                    resolve_discord_user(state, Some(PRIVATE), uid);
                push_unique(
                    &mut local,
                    &mut seen_ids,
                    uid.clone(),
                    name,
                    username,
                    avatar,
                    color,
                    false,
                );
            }
        }
        SearchScope::Server(guild_id) => {
            for m in state
                .members
                .iter()
                .flatten()
                .flatten()
                .chain(&state.found_members)
            {
                #[allow(unused_mut)]
                let mut username = m.username.clone();
                #[cfg(feature = "discord")]
                if username.is_none()
                    && let Some(names) = &state.discord_names
                {
                    username = names.read().username(&m.id).map(str::to_owned);
                }
                let avatar = m
                    .avatar
                    .clone()
                    .filter(|u| !u.is_empty())
                    .or_else(|| fallback_avatar(state, Some(guild_id), &m.id));
                push_unique(
                    &mut local,
                    &mut seen_ids,
                    m.id.clone(),
                    m.name.clone(),
                    username,
                    avatar,
                    m.color,
                    false,
                );
            }
            #[cfg(feature = "discord")]
            if let Some(names_lock) = &state.discord_names {
                let ids = names_lock.read().guild_members(guild_id);
                for uid in ids {
                    let (name, username, avatar, color) =
                        resolve_discord_user(state, Some(guild_id), &uid);
                    push_unique(
                        &mut local,
                        &mut seen_ids,
                        uid,
                        name,
                        username,
                        avatar,
                        color,
                        false,
                    );
                }
            }
            if let Some(me) = state.discord_user.as_deref() {
                let (name, username, avatar, color) =
                    resolve_discord_user(state, Some(guild_id), me);
                push_unique(
                    &mut local,
                    &mut seen_ids,
                    me.to_owned(),
                    name,
                    username,
                    avatar,
                    color,
                    false,
                );
            }
        }
        SearchScope::Unknown => {
            for c in state
                .mention_candidates()
                .into_iter()
                .filter(|c| !c.group && !c.channel)
            {
                let id = c.username.clone().unwrap_or_else(|| c.name.clone());
                push_unique(
                    &mut local,
                    &mut seen_ids,
                    id,
                    c.name,
                    c.username,
                    c.avatar,
                    c.color,
                    false,
                );
            }
        }
    }

    let matches_query = |u: &UserCandidate| -> bool {
        if val_lower.is_empty() {
            return true;
        }
        u.name.to_lowercase().contains(&val_lower)
            || u.username
                .as_deref()
                .is_some_and(|un| un.to_lowercase().contains(&val_lower))
    };

    let mut recent_rank: HashMap<&str, usize> = HashMap::new();
    for msg in state.messages.iter().rev() {
        let uid = discord::sender_user(&msg.sender)
            .or_else(|| (!msg.sender.is_empty()).then_some(msg.sender.as_str()));
        if let Some(uid) = uid {
            let rank = recent_rank.len();
            recent_rank.entry(uid).or_insert(rank);
        }
    }
    let in_voice: HashSet<&str> = state
        .voice
        .participants
        .iter()
        .flat_map(|p| [p.id.as_str(), p.person.as_str()])
        .filter(|id| !id.is_empty())
        .collect();
    let online_ids: HashSet<&str> = state
        .members
        .iter()
        .flatten()
        .flatten()
        .filter(|m| {
            matches!(
                m.presence,
                Some(
                    yapfast_core::chat::Presence::Online
                        | yapfast_core::chat::Presence::Mobile
                        | yapfast_core::chat::Presence::Idle
                        | yapfast_core::chat::Presence::DoNotDisturb
                )
            )
        })
        .map(|m| m.id.as_str())
        .collect();
    let priority = |u: &UserCandidate| -> (u8, usize) {
        if let Some(&rank) = recent_rank.get(u.id.as_str()) {
            (0, rank)
        } else if in_voice.contains(u.id.as_str()) {
            (1, 0)
        } else if online_ids.contains(u.id.as_str()) {
            (2, 0)
        } else {
            (3, 0)
        }
    };

    local.retain(matches_query);
    local.sort_by(|a, b| {
        priority(a)
            .cmp(&priority(b))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.username.cmp(&b.username))
            .then_with(|| a.id.cmp(&b.id))
    });

    if val_lower.is_empty() {
        local.truncate(20);
        return local;
    }

    // Typed queries include clearly labeled external known users/friends below scope members.
    let mut external: Vec<UserCandidate> = Vec::new();
    for f in &state.friends {
        if seen_ids.contains(&f.id) {
            continue;
        }
        let (_, username, avatar, _) = resolve_discord_user(state, None, &f.id);
        push_unique(
            &mut external,
            &mut seen_ids,
            f.id.clone(),
            f.name.clone(),
            username,
            avatar.or_else(|| f.avatar.clone()),
            None,
            true,
        );
    }
    #[cfg(feature = "discord")]
    if let Some(names_lock) = &state.discord_names {
        let extra_ids = names_lock.read().search_people(None, filter_value);
        for uid in extra_ids {
            if seen_ids.contains(&uid) {
                continue;
            }
            let (name, username, avatar, _) = resolve_discord_user(state, None, &uid);
            push_unique(
                &mut external,
                &mut seen_ids,
                uid,
                name,
                username,
                avatar,
                None,
                true,
            );
        }
    }
    let _ = guild;
    external.retain(matches_query);
    external.sort_by(|a, b| {
        b.friend
            .cmp(&a.friend)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.username.cmp(&b.username))
            .then_with(|| a.id.cmp(&b.id))
    });

    local.truncate(15);
    let remaining = 20usize.saturating_sub(local.len()).max(5);
    external.truncate(remaining);
    local.extend(external);
    local
}

fn person_filter_item(
    state: &AppState,
    pictures: &mut HashMap<String, slint::Image>,
    role_colors: bool,
    key_lower: &str,
    external_tag: &str,
    heading: SharedString,
    u: UserCandidate,
) -> SearchFilterItem {
    let token = if let Some(un) = &u.username {
        if un.contains(' ') {
            format!("{key_lower}:@\"{un}\" ")
        } else {
            format!("{key_lower}:@{un} ")
        }
    } else if u.name.contains(' ') {
        format!("{key_lower}:\"{}\" ", u.name)
    } else {
        format!("{key_lower}:{} ", u.name)
    };
    let friend_word = super::i18n::tr("Friend", "Друг");
    let detail = match (u.username.as_deref(), u.external, u.friend) {
        (Some(un), false, _) => format!("@{un}"),
        (None, false, _) => String::new(),
        (Some(un), true, true) => format!("@{un} · {friend_word} · {external_tag}"),
        (Some(un), true, false) => format!("@{un} · {external_tag}"),
        (None, true, true) => format!("{friend_word} · {external_tag}"),
        (None, true, false) => external_tag.to_owned(),
    };
    SearchFilterItem {
        kind: 1,
        token: token.into(),
        label: u.name.as_str().into(),
        detail: detail.into(),
        avatar: cached_picture(pictures, state, u.avatar.as_deref()),
        picture_url: u.avatar.as_deref().unwrap_or_default().into(),
        initial: initial(&u.name),
        tint: tint(&u.name),
        color: if role_colors {
            role_color(u.color)
        } else {
            Default::default()
        },
        has_color: role_colors && u.color.is_some(),
        heading,
        user_id: u.id.into(),
        external: u.external,
    }
}

/// Collects uncached avatar URLs shown in user suggestions, capped to avoid burst fetches.
pub(super) fn missing_suggestion_avatars(
    state: &AppState,
    items: &[SearchFilterItem],
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for item in items {
        if item.kind != 1 || item.picture_url.is_empty() {
            continue;
        }
        let url = item.picture_url.as_str();
        if !state.pictures.contains_key(url) && seen.insert(url.to_owned()) {
            urls.push(url.to_owned());
            if urls.len() >= 20 {
                break;
            }
        }
    }
    urls
}

/// Computes the search filter suggestions based on the current search text.
#[cfg(test)]
pub(super) fn compute_search_suggestions(
    state: &AppState,
    text: &str,
    pictures: &mut HashMap<String, slint::Image>,
    role_colors: bool,
) -> Vec<SearchFilterItem> {
    compute_search_suggestions_at(state, text, text.chars().count(), pictures, role_colors)
}
pub(super) fn compute_search_suggestions_at(
    state: &AppState,
    text: &str,
    caret: usize,
    pictures: &mut HashMap<String, slint::Image>,
    role_colors: bool,
) -> Vec<SearchFilterItem> {
    let in_server = match &state.navigation {
        yapfast_core::application::Navigation::Server(id) => {
            id.starts_with("discord:") || (id != "friends" && id != "dms")
        }
        _ => false,
    } || state
        .search_place()
        .as_deref()
        .is_some_and(|p| discord::parse_server(p).is_some());

    let last_token = active_token_span(text, caret).map_or("", |(start, end)| &text[start..end]);

    let make_category_item = |idx: usize, (cat, desc): &(&str, &str)| SearchFilterItem {
        kind: 0,
        token: (*cat).into(),
        label: (*cat).into(),
        detail: (*desc).into(),
        avatar: Default::default(),
        picture_url: SharedString::default(),
        initial: Default::default(),
        tint: Default::default(),
        color: Default::default(),
        has_color: false,
        heading: if idx == 0 {
            super::i18n::tr("SEARCH OPTIONS", "ПАРАМЕТРЫ ПОИСКА").into()
        } else {
            SharedString::default()
        },
        user_id: SharedString::default(),
        external: false,
    };

    if last_token.is_empty() {
        let mut items: Vec<SearchFilterItem> = categories()
            .into_iter()
            .filter(|(cat, _)| in_server || *cat != "in:")
            .enumerate()
            .map(|(idx, pair)| make_category_item(idx, &pair))
            .collect();
        if !text.to_ascii_lowercase().contains("from:") {
            let recent_users = collect_person_candidates(state, "");
            for (idx, u) in recent_users.into_iter().take(6).enumerate() {
                let heading = if idx == 0 {
                    super::i18n::tr("RECENTLY ACTIVE", "НЕДАВНО АКТИВНЫЕ").into()
                } else {
                    SharedString::default()
                };
                items.push(person_filter_item(
                    state,
                    pictures,
                    role_colors,
                    "from",
                    "",
                    heading,
                    u,
                ));
            }
        }
        return items;
    }

    if let Some((key, value)) = last_token.split_once(':') {
        let key_canon = canonical_key(key).unwrap_or("");
        let val_filter = value
            .trim_matches('"')
            .trim_start_matches('@')
            .trim_start_matches('#');
        let val_lower = val_filter.to_lowercase();

        match key_canon {
            "from" | "mentions" => {
                let external_tag = match active_scope(state) {
                    SearchScope::Server(_) => super::i18n::tr("Not in server", "Не на сервере"),
                    SearchScope::GroupDm(_) => super::i18n::tr("Not in group", "Не в группе"),
                    SearchScope::OneToOneDm(_) => super::i18n::tr("Not in DM", "Не в ЛС"),
                    SearchScope::Unknown => super::i18n::tr("External", "Внешний"),
                };
                let users = collect_person_candidates(state, val_filter);
                let mut seen_external_header = false;
                return users
                    .into_iter()
                    .enumerate()
                    .map(|(idx, u)| {
                        let heading = if idx == 0 {
                            if key_canon == "from" {
                                super::i18n::tr("FROM USERS", "ОТ ПОЛЬЗОВАТЕЛЕЙ").into()
                            } else {
                                super::i18n::tr("MENTIONS", "УПОМИНАНИЯ").into()
                            }
                        } else if u.external && !seen_external_header {
                            seen_external_header = true;
                            super::i18n::tr("OTHER KNOWN USERS", "ДРУГИЕ ПОЛЬЗОВАТЕЛИ").into()
                        } else {
                            SharedString::default()
                        };
                        person_filter_item(
                            state,
                            pictures,
                            role_colors,
                            key_canon,
                            external_tag,
                            heading,
                            u,
                        )
                    })
                    .collect();
            }
            "in" => {
                if !in_server {
                    return Vec::new();
                }
                let channels = state.mention_candidates();
                return channels
                    .into_iter()
                    .filter(|c| c.channel && !c.voice)
                    .filter(|c| val_lower.is_empty() || c.name.to_lowercase().contains(&val_lower))
                    .take(20)
                    .enumerate()
                    .map(|(idx, c)| {
                        let token = format!("in:{} ", c.name);
                        SearchFilterItem {
                            kind: 2,
                            token: token.into(),
                            label: c.name.as_str().into(),
                            detail: super::i18n::tr("channel", "канал").into(),
                            avatar: Default::default(),
                            picture_url: SharedString::default(),
                            initial: Default::default(),
                            tint: Default::default(),
                            color: Default::default(),
                            has_color: false,
                            heading: if idx == 0 {
                                super::i18n::tr("CHANNELS", "КАНАЛЫ").into()
                            } else {
                                SharedString::default()
                            },
                            user_id: SharedString::default(),
                            external: false,
                        }
                    })
                    .collect();
            }
            "has" => {
                return has_options()
                    .into_iter()
                    .filter(|(name, _)| {
                        val_lower.is_empty() || name.to_lowercase().contains(&val_lower)
                    })
                    .enumerate()
                    .map(|(idx, (name, desc))| {
                        let token = format!("has:{name} ");
                        SearchFilterItem {
                            kind: 3,
                            token: token.into(),
                            label: name.into(),
                            detail: desc.into(),
                            avatar: Default::default(),
                            picture_url: SharedString::default(),
                            initial: Default::default(),
                            tint: Default::default(),
                            color: Default::default(),
                            has_color: false,
                            heading: if idx == 0 {
                                super::i18n::tr("CONTENT TYPES", "ТИПЫ КОНТЕНТА").into()
                            } else {
                                SharedString::default()
                            },
                            user_id: SharedString::default(),
                            external: false,
                        }
                    })
                    .collect();
            }
            "before" | "after" | "during" => {
                let today = Local::now().format("%Y-%m-%d").to_string();
                let yesterday = (Local::now().date_naive() - chrono::Duration::days(1))
                    .format("%Y-%m-%d")
                    .to_string();
                let options = [
                    (
                        format!("{key_canon}:{today} "),
                        super::i18n::tr("Today", "Сегодня"),
                        today.as_str(),
                    ),
                    (
                        format!("{key_canon}:{yesterday} "),
                        super::i18n::tr("Yesterday", "Вчера"),
                        yesterday.as_str(),
                    ),
                    (
                        format!("{key_canon}:YYYY-MM-DD"),
                        super::i18n::tr("Format", "Формат"),
                        super::i18n::tr("YYYY-MM-DD", "ГГГГ-ММ-ДД"),
                    ),
                ];
                return options
                    .into_iter()
                    .enumerate()
                    .map(|(idx, (tok, lbl, det))| SearchFilterItem {
                        kind: 4,
                        token: tok.into(),
                        label: lbl.into(),
                        detail: det.into(),
                        avatar: Default::default(),
                        picture_url: SharedString::default(),
                        initial: Default::default(),
                        tint: Default::default(),
                        color: Default::default(),
                        has_color: false,
                        heading: if idx == 0 {
                            super::i18n::tr("DATES", "ДАТЫ").into()
                        } else {
                            SharedString::default()
                        },
                        user_id: SharedString::default(),
                        external: false,
                    })
                    .collect();
            }
            "pinned" => {
                let options = [
                    (
                        "pinned:true ",
                        "true",
                        super::i18n::tr("Only pinned messages", "Только закреплённые сообщения"),
                    ),
                    (
                        "pinned:false ",
                        "false",
                        super::i18n::tr(
                            "Exclude pinned messages",
                            "Исключить закреплённые сообщения",
                        ),
                    ),
                ];
                return options
                    .into_iter()
                    .filter(|(_, lbl, _)| val_lower.is_empty() || lbl.starts_with(&val_lower))
                    .enumerate()
                    .map(|(idx, (tok, lbl, det))| SearchFilterItem {
                        kind: 4,
                        token: tok.into(),
                        label: lbl.into(),
                        detail: det.into(),
                        avatar: Default::default(),
                        picture_url: SharedString::default(),
                        initial: Default::default(),
                        tint: Default::default(),
                        color: Default::default(),
                        has_color: false,
                        heading: if idx == 0 {
                            super::i18n::tr("PINNED", "ЗАКРЕПЛЁННЫЕ").into()
                        } else {
                            SharedString::default()
                        },
                        user_id: SharedString::default(),
                        external: false,
                    })
                    .collect();
            }
            _ => {}
        }
    }

    // Partial word without colon: match categories or return all
    let token_lower = last_token.to_lowercase();
    let cats = categories();
    let matching: Vec<_> = cats
        .iter()
        .filter(|(cat, _)| in_server || *cat != "in:")
        .filter(|(cat, _)| cat.starts_with(&token_lower) || cat.contains(&token_lower))
        .enumerate()
        .map(|(idx, pair)| make_category_item(idx, pair))
        .collect();

    if !matching.is_empty() {
        matching
    } else {
        cats.iter()
            .filter(|(cat, _)| in_server || *cat != "in:")
            .enumerate()
            .map(|(idx, pair)| make_category_item(idx, pair))
            .collect()
    }
}

/// Returns `true` only when the token at `caret_chars` is actively completing a
/// search filter operator or filter value (e.g. `fr`, `from:al`, `has:im`), so
/// `Tab` autocompletes filters without ever clobbering arbitrary plain search words.
pub(super) fn can_tab_complete_at(query: &str, caret_chars: usize, in_server: bool) -> bool {
    let Some((start, end)) = active_token_span(query, caret_chars) else {
        return false;
    };
    let active = &query[start..end];
    if active.is_empty() {
        return false;
    }
    if active.contains(':') {
        return true;
    }
    let lower = active.to_lowercase();
    categories()
        .iter()
        .filter(|(cat, _)| in_server || *cat != "in:")
        .any(|(cat, _)| cat.starts_with(&lower))
}

/// Applies a selected search suggestion at `caret_chars`, replacing only the active
/// token span while preserving surrounding query text and unrelated filters.
/// Returns `(updated_query, new_caret_chars)`.
pub(super) fn apply_search_suggestion_at(
    current_query: &str,
    caret_chars: usize,
    kind: i32,
    token: &str,
    label: &str,
) -> (String, usize) {
    let caret = char_offset_to_byte(current_query, caret_chars);
    if let Some((start, end)) = active_token_span(current_query, caret_chars) {
        let prefix = &current_query[..start];
        let suffix = &current_query[end..];
        let active = &current_query[start..end];
        // Clicking a category helper (e.g. `from:`, `has:`) while on an unrelated
        // plain search word preserves that word and appends ` from:` instead of erasing it.
        if kind == 0 && !active.is_empty() && !active.contains(':') {
            let active_lower = active.to_lowercase();
            let tok_lower = token.to_ascii_lowercase();
            if !tok_lower.starts_with(&active_lower) {
                let mut out = String::with_capacity(current_query.len() + 1 + token.len());
                out.push_str(&current_query[..end]);
                out.push(' ');
                out.push_str(token);
                let new_caret_byte = out.len();
                out.push_str(suffix);
                let next = out[..new_caret_byte].chars().count();
                return (out, next);
            }
        }
        let inserted = if kind == 1
            && let Some((raw_key, _)) = active.split_once(':')
            && let Some(canon) = canonical_key(raw_key)
            && matches!(canon, "from" | "mentions")
        {
            let canon_op = format!("{canon}:");
            if token.to_ascii_lowercase().starts_with(&canon_op) {
                token.to_owned()
            } else if label.contains(' ') {
                format!("{canon_op}\"{label}\" ")
            } else {
                format!("{canon_op}{label} ")
            }
        } else if kind == 2 {
            format!("in:{label} ")
        } else if kind == 3 {
            format!("has:{label} ")
        } else {
            token.to_owned()
        };
        // Avoid double spaces when suffix already begins with whitespace.
        let inserted_trimmed = if suffix.starts_with(char::is_whitespace) && inserted.ends_with(' ')
        {
            &inserted[..inserted.len() - 1]
        } else {
            inserted.as_str()
        };
        let mut out = String::with_capacity(prefix.len() + inserted_trimmed.len() + suffix.len());
        out.push_str(prefix);
        out.push_str(inserted_trimmed);
        let new_caret_byte = out.len();
        out.push_str(suffix);
        let next = out[..new_caret_byte].chars().count();
        return (out, next);
    }
    let prefix = &current_query[..caret];
    let suffix = &current_query[caret..];
    let sep = if !prefix.is_empty() && !prefix.ends_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    let mut out = format!("{prefix}{sep}{token}{suffix}");
    let new_caret = prefix.chars().count() + sep.chars().count() + token.chars().count();
    if out.contains("  ") && suffix.starts_with(' ') && token.ends_with(' ') {
        let at = prefix.len() + sep.len() + token.len();
        if out.as_bytes().get(at) == Some(&b' ') {
            out.remove(at);
        }
    }
    (out, new_caret)
}

#[cfg(test)]
pub(super) fn apply_search_suggestion(text: &str, kind: i32, token: &str, label: &str) -> String {
    apply_search_suggestion_at(text, text.chars().count(), kind, token, label).0
}

/// Highlights search keywords in the message body using bold markdown styling.
pub(super) fn highlight_search_terms(text: &str, query: &str) -> String {
    #[cfg(feature = "discord")]
    let content_owned;
    #[cfg(feature = "discord")]
    let content = {
        let Ok(parsed) = yapfast_core::yapfast_discord::search::Query::parse(query) else {
            return text.to_string();
        };
        content_owned = parsed.content;
        content_owned.as_str()
    };
    #[cfg(not(feature = "discord"))]
    let content = query;
    if content.trim().is_empty() {
        return text.to_string();
    }
    let mut terms: Vec<String> = Vec::new();
    let mut in_quotes = false;
    let mut current = String::new();
    for ch in content.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                if !in_quotes && !current.trim().is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
            }
            ch if ch.is_whitespace() && !in_quotes => {
                if !current.trim().is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        terms.push(current);
    }
    let terms: Vec<String> = terms
        .into_iter()
        .map(|t| t.trim().to_lowercase())
        .filter(|t| t.len() >= 2)
        .collect();
    if terms.is_empty() {
        return text.to_string();
    }

    let mut result = text.to_string();
    for term in terms {
        let lower = result.to_lowercase();
        // Lowercasing can change both the byte length and the number of
        // characters (for example, U+0130). Translate whole character
        // boundaries back to offsets in the original text.
        let boundaries = (!result.is_ascii()).then(|| {
            let mut boundaries = Vec::with_capacity(result.len() + 1);
            let mut offset = 0;
            for (original, ch) in result.char_indices() {
                boundaries.push((offset, original));
                offset += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
            }
            boundaries.push((offset, result.len()));
            boundaries
        });
        let original = |offset| {
            let Some(boundaries) = &boundaries else {
                return Some(offset);
            };
            boundaries
                .binary_search_by_key(&offset, |&(lower, _)| lower)
                .ok()
                .map(|index| boundaries[index].1)
        };
        let matches: Vec<_> = lower
            .match_indices(&term)
            .filter_map(|(start, matched)| {
                Some((original(start)?, original(start + matched.len())?))
            })
            .filter(|&(start, end)| {
                let before = &result[..start];
                let after = &result[end..];
                let in_link = before
                    .rfind("http://")
                    .or_else(|| before.rfind("https://"))
                    .is_some_and(|http_idx| !before[http_idx..].contains(' '));
                let already_bold = before.ends_with("**") && after.starts_with("**");
                !in_link && !already_bold
            })
            .collect();
        for (start, end) in matches.into_iter().rev() {
            result.insert_str(end, "**");
            result.insert_str(start, "**");
        }
    }
    result
}

#[cfg(all(test, feature = "discord"))]
#[test]
fn search_highlight_keeps_unicode_character_boundaries() {
    assert_eq!(highlight_search_terms("İЖ потом", "потом"), "İЖ **потом**");
    assert_eq!(highlight_search_terms("İЖ", "i\u{307}ж"), "**İЖ**");
    assert_eq!(
        highlight_search_terms("https://example.test/İЖ потом", "потом i\u{307}ж"),
        "https://example.test/İЖ **потом**"
    );
}

#[cfg(test)]
#[test]
fn cursor_aware_filters_edit_middle_cyrillic_and_quoted_tokens_preserving_neighbors() {
    // Middle-of-query Cyrillic filter editing:
    let q = "привет от:Алиса has:image";
    let caret_in_from = "привет от:Али".chars().count();
    assert_eq!(
        active_person_filter_query_at(q, caret_in_from),
        Some((SearchUserFilter::From, "Алиса"))
    );
    // Replace ONLY the middle `от:Алиса` token while preserving `привет ` and ` has:image`!
    let (updated, new_caret) =
        apply_search_suggestion_at(q, caret_in_from, 1, "from:@alice ", "alice");
    assert_eq!(updated, "привет from:@alice has:image");
    assert_eq!(new_caret, "привет from:@alice".chars().count());

    // Quoted name with spaces stays one token:
    let q2 = "from:\"Иван Петров\" mentions:bob";
    let caret_in_quoted = "from:\"Иван П".chars().count();
    assert_eq!(
        active_person_filter_query_at(q2, caret_in_quoted),
        Some((SearchUserFilter::From, "Иван Петров"))
    );
    let (updated2, _) = apply_search_suggestion_at(q2, caret_in_quoted, 1, "from:@ivan ", "ivan");
    assert_eq!(updated2, "from:@ivan mentions:bob");

    // Caret on whitespace outside any token yields None.
    assert_eq!(active_person_filter_query_at("from:a  has:link", 7), None);
}
