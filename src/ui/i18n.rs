//! Desktop UI localization helpers (`English` and `Russian`) backed by
//! `yapfast_core::clock`'s zero-allocation atomic language state.

pub(crate) use yapfast_core::clock::{Language, language, tr};

pub(crate) fn is_ru() -> bool {
    language() == Language::Russian
}

pub(crate) fn ru_plural(
    n: u64,
    one: &'static str,
    few: &'static str,
    many: &'static str,
) -> &'static str {
    let mod100 = n % 100;
    let mod10 = n % 10;
    if (11..=14).contains(&mod100) {
        many
    } else if mod10 == 1 {
        one
    } else if (2..=4).contains(&mod10) {
        few
    } else {
        many
    }
}

pub(crate) fn votes_label(votes: u32) -> String {
    if is_ru() {
        format!(
            "{votes} {}",
            ru_plural(votes.into(), "голос", "голоса", "голосов")
        )
    } else if votes == 1 {
        "1 vote".to_owned()
    } else {
        format!("{votes} votes")
    }
}

#[cfg(feature = "discord")]
pub(crate) fn tracks_this_week(tracks: u32) -> String {
    if is_ru() {
        format!(
            "{tracks} {} за эту неделю",
            ru_plural(tracks.into(), "трек", "трека", "треков")
        )
    } else if tracks == 1 {
        "1 track this week".to_owned()
    } else {
        format!("{tracks} tracks this week")
    }
}

pub(crate) fn mutual_label(count: usize, friend: bool, shared: bool) -> String {
    if is_ru() {
        let n = count as u64;
        if friend {
            if shared {
                format!(
                    "{count} {} {}",
                    ru_plural(n, "общий", "общих", "общих"),
                    ru_plural(n, "друг", "друга", "друзей")
                )
            } else {
                format!("{count} {}", ru_plural(n, "друг", "друга", "друзей"))
            }
        } else if shared {
            format!(
                "{count} {} {}",
                ru_plural(n, "общий", "общих", "общих"),
                ru_plural(n, "сервер", "сервера", "серверов")
            )
        } else {
            format!("{count} {}", ru_plural(n, "сервер", "сервера", "серверов"))
        }
    } else {
        let what = if friend { "friend" } else { "server" };
        let plural = if count == 1 { "" } else { "s" };
        if shared {
            format!("{count} mutual {what}{plural}")
        } else {
            format!("{count} {what}{plural}")
        }
    }
}
