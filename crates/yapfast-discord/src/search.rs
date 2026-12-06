//! A search of messages as Discord's search box takes it: words, and
//! filters such as `from:bob`, `in:general` and `has:image`, which become
//! the query string of `GET /guilds/{id}/messages/search` or
//! `GET /channels/{id}/messages/search`.

use chrono::{Local, NaiveDate, TimeZone};

/// A person token parsed from `from:` or `mentions:`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersonTerm {
    pub text: String,
    /// True when the user prefixed the value with `@` (e.g. `from:@alice`).
    pub explicit_username: bool,
}

impl PersonTerm {
    pub fn display(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            explicit_username: false,
        }
    }

    pub fn username(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            explicit_username: true,
        }
    }
}

/// What a search's text asks for. Names are as typed; the service finds
/// the people and channels they name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The words to find, without the filters.
    pub content: String,
    /// `from:`, who wrote it.
    pub from: Vec<PersonTerm>,
    /// `mentions:`, whom it mentions.
    pub mentions: Vec<PersonTerm>,
    /// `in:`, the server's channels it's in, without their `#`.
    pub channels: Vec<String>,
    /// `has:`, what it carries, as Discord's `has` names it.
    pub has: Vec<&'static str>,
    /// `after:` and `before:`, or `during:`: the snowflakes it falls
    /// between, as `min_id` and `max_id`.
    pub min_id: Option<u64>,
    pub max_id: Option<u64>,
    /// `pinned:true` or `pinned:false`.
    pub pinned: Option<bool>,
}

/// What `has:` takes, as Discord's search box offers it, and the name its
/// API gives each: a forwarded message is a snapshot.
const HAS: [(&str, &str); 9] = [
    ("link", "link"),
    ("embed", "embed"),
    ("poll", "poll"),
    ("file", "file"),
    ("video", "video"),
    ("image", "image"),
    ("sound", "sound"),
    ("sticker", "sticker"),
    ("forward", "snapshot"),
];

/// When Discord's snowflakes start: 2015 began, in Unix milliseconds.
const DISCORD_EPOCH: u64 = 1_420_070_400_000;

/// Maps English and Russian search filter keys to Discord's canonical filter name.
pub fn canonical_filter_key(key: &str) -> Option<&'static str> {
    match key.to_lowercase().as_str() {
        "from" | "от" => Some("from"),
        "mentions" | "упоминает" | "упоминания" => Some("mentions"),
        "in" | "в" => Some("in"),
        "has" | "имеет" | "содержит" => Some("has"),
        "before" | "до" => Some("before"),
        "after" | "после" => Some("after"),
        "during" | "дата" | "в-день" | "за" => Some("during"),
        "pinned" | "закреплено" | "закрепленные" | "закреплённые" => {
            Some("pinned")
        }
        _ => None,
    }
}

/// Maps English and Russian `has:` values to Discord's wire parameter.
pub fn canonical_has_value(value: &str) -> Option<&'static str> {
    if let Some((_, wire)) = HAS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(value))
    {
        return Some(*wire);
    }
    match value.to_lowercase().as_str() {
        "ссылка" | "ссылки" => Some("link"),
        "эмбед" | "вложение" => Some("embed"),
        "опрос" | "опросы" => Some("poll"),
        "файл" | "файлы" => Some("file"),
        "видео" => Some("video"),
        "картинка" | "картинки" | "изображение" | "фото" => {
            Some("image")
        }
        "звук" | "аудио" | "голосовое" => Some("sound"),
        "стикер" | "стикеры" => Some("sticker"),
        "пересылка" | "пересланное" => Some("snapshot"),
        _ => None,
    }
}

/// Extracts recognized filter tokens from a search query for UI filter chips:
/// `(raw_token, canonical_key, value)`.
pub fn filter_chips(text: &str) -> Vec<(String, &'static str, String)> {
    tokens(text)
        .into_iter()
        .filter_map(|token| {
            let (key, value) = token.split_once(':')?;
            if value.is_empty() {
                return None;
            }
            let canonical = canonical_filter_key(key)?;
            let clean_val = value.trim_matches('"').to_owned();
            if clean_val.is_empty() {
                return None;
            }
            Some((token, canonical, clean_val))
        })
        .collect()
}

/// Removes one exact filter token (by index among recognized filter tokens)
/// from `text` while keeping the rest of the query intact.
pub fn remove_filter_chip(text: &str, chip_index: usize) -> String {
    let mut seen = 0usize;
    let mut kept = Vec::new();
    for token in tokens(text) {
        let is_chip = token.split_once(':').is_some_and(|(key, value)| {
            !value.trim_matches('"').is_empty() && canonical_filter_key(key).is_some()
        });
        if is_chip {
            if seen == chip_index {
                seen += 1;
                continue;
            }
            seen += 1;
        }
        kept.push(token);
    }
    kept.join(" ")
}

impl Query {
    /// Reads a search's text: filters where a word starts with one, a
    /// value in quotes when it has spaces, and the rest as the words to
    /// find. A filter Discord doesn't know stays a word, as `http://` does.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut query = Self::default();
        let mut words = Vec::new();
        for token in tokens(text) {
            let Some((canonical, value)) = token.split_once(':').and_then(|(key, value)| {
                (!value.is_empty())
                    .then(|| canonical_filter_key(key).map(|canonical| (canonical, value)))
                    .flatten()
            }) else {
                words.push(token);
                continue;
            };
            let value = value.trim_matches('"');
            match canonical {
                "from" => {
                    if let Some(term) = parse_person_term(value) {
                        query.from.push(term);
                    }
                }
                "mentions" => {
                    if let Some(term) = parse_person_term(value) {
                        query.mentions.push(term);
                    }
                }
                "in" => query
                    .channels
                    .push(value.trim_start_matches('#').to_owned()),
                "has" => {
                    let has = canonical_has_value(value).ok_or_else(|| {
                        format!("has: takes {}.", HAS.map(|(name, _)| name).join(", "))
                    })?;
                    query.has.push(has);
                }
                "pinned" => {
                    query.pinned = Some(match value.to_lowercase().as_str() {
                        "true" | "yes" | "да" | "1" => true,
                        "false" | "no" | "нет" | "0" => false,
                        _ => return Err("pinned: takes true or false.".into()),
                    })
                }
                day => {
                    let (start, end) = day_span(value)?;
                    match day {
                        "before" => query.max_id = Some(start),
                        "after" => query.min_id = Some(end),
                        _ => (query.min_id, query.max_id) = (Some(start), Some(end)),
                    }
                }
            }
        }
        query.content = words.join(" ");
        Ok(query)
    }

    /// Whether it asks for nothing at all.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    /// The query string for Discord, without the people and channels,
    /// which the service adds by id.
    pub fn params(&self) -> Vec<(&'static str, String)> {
        let mut params = Vec::new();
        if !self.content.is_empty() {
            params.push(("content", self.content.clone()));
        }
        params.extend(self.has.iter().map(|has| ("has", (*has).to_owned())));
        params.extend(self.min_id.map(|id| ("min_id", id.to_string())));
        params.extend(self.max_id.map(|id| ("max_id", id.to_string())));
        params.extend(self.pinned.map(|pinned| ("pinned", pinned.to_string())));
        params
    }
}

fn parse_person_term(value: &str) -> Option<PersonTerm> {
    let trimmed = value.trim().trim_matches('"').trim();
    let explicit_username = trimmed.starts_with('@');
    let text = trimmed
        .trim_start_matches('@')
        .trim()
        .trim_matches('"')
        .trim();
    (!text.is_empty()).then(|| PersonTerm {
        text: text.to_owned(),
        explicit_username,
    })
}

/// The words of a search, a quoted part, even after a filter's colon,
/// kept whole with its quotes.
fn tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    for character in text.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                token.push(character);
            }
            character if character.is_whitespace() && !quoted => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
            character => token.push(character),
        }
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

/// The snowflakes at the start of a day, `YYYY-MM-DD` in local time, and of
/// the next.
fn day_span(day: &str) -> Result<(u64, u64), String> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .map_err(|_| format!("Yapfast reads dates as 2026-10-13, not {day}."))?;
    let start = |date: NaiveDate| {
        let midnight = date.and_hms_opt(0, 0, 0)?;
        let at = Local.from_local_datetime(&midnight).earliest()?;
        u64::try_from(at.timestamp_millis()).ok()
    };
    let next = date.succ_opt();
    match (start(date), next.and_then(start)) {
        (Some(start), Some(end)) => Ok((snowflake(start), snowflake(end))),
        _ => Err(format!("Discord can't search around {day}.")),
    }
}

/// The smallest snowflake made at a Unix time in milliseconds.
pub fn snowflake(ms: u64) -> u64 {
    ms.saturating_sub(DISCORD_EPOCH) << 22
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_filters_and_keeps_the_rest_as_words() {
        let query =
            Query::parse(r#"trip from:@bob in:#general has:Image mentions:"Carol M" notes"#)
                .unwrap();
        assert_eq!(query.content, "trip notes");
        assert_eq!(query.from, [PersonTerm::username("bob")]);
        assert_eq!(query.channels, ["general"]);
        assert_eq!(query.has, ["image"]);
        assert_eq!(query.mentions, [PersonTerm::display("Carol M")]);
        assert_eq!(
            query.params(),
            [("content", "trip notes".into()), ("has", "image".into())]
        );
        let quoted_handle =
            Query::parse(r#"from:@"alex.new" mentions:"Alex (@alex.new)" pinned:false"#).unwrap();
        assert_eq!(quoted_handle.from, [PersonTerm::username("alex.new")]);
        assert_eq!(
            quoted_handle.mentions,
            [PersonTerm::display("Alex (@alex.new)")]
        );
        assert_eq!(quoted_handle.pinned, Some(false));
        let forwarded = Query::parse("has:forward pinned:true").unwrap();
        assert_eq!(forwarded.has, ["snapshot"]);
        assert_eq!(forwarded.pinned, Some(true));
        assert!(forwarded.content.is_empty() && !forwarded.is_empty());
    }

    #[test]
    fn unknown_filters_and_empty_values_are_words() {
        let query = Query::parse("see https://example.com at: 10:30").unwrap();
        assert_eq!(query.content, "see https://example.com at: 10:30");
        assert!(Query::parse("from:").unwrap().from.is_empty());
        assert!(Query::parse("  ").unwrap().is_empty());
    }

    #[test]
    fn refuses_what_discord_wouldnt_take() {
        assert!(Query::parse("has:pictures").unwrap_err().contains("image"));
        assert!(Query::parse("before:yesterday").is_err());
        assert!(Query::parse("pinned:maybe").is_err());
    }

    #[test]
    fn days_become_snowflakes_around_them() {
        let during = Query::parse("during:2026-10-13").unwrap();
        let (start, end) = (during.min_id.unwrap(), during.max_id.unwrap());
        // A day is 86,400,000 ms, give or take a change of clocks.
        let day = (end - start) >> 22;
        assert!((82_800_000..=90_000_000).contains(&day), "{day}");
        assert_eq!(
            Query::parse("before:2026-10-13").unwrap().max_id,
            Some(start)
        );
        assert_eq!(Query::parse("after:2026-10-13").unwrap().min_id, Some(end));
        assert_eq!(snowflake(DISCORD_EPOCH + 1), 1 << 22);
    }
}
