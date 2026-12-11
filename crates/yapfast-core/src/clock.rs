//! Message times and days in the local time zone and the chosen date format.

use std::sync::atomic::{AtomicU8, Ordering};

use chrono::{DateTime, Datelike, Local, TimeZone, Weekday};

/// Active UI language for localized timestamps and status copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    English,
    Russian,
}

static LANGUAGE: AtomicU8 = AtomicU8::new(0);

/// Sets the active language across timestamps and core status messages.
pub fn set_language(language: Language) {
    let raw = match language {
        Language::English => 0,
        Language::Russian => 1,
    };
    LANGUAGE.store(raw, Ordering::Relaxed);
}

/// Active language across timestamps and core status messages.
pub fn language() -> Language {
    match LANGUAGE.load(Ordering::Relaxed) {
        1 => Language::Russian,
        _ => Language::English,
    }
}

/// Returns `ru` when Russian is active and `en` otherwise, with zero allocation.
pub fn tr(en: &'static str, ru: &'static str) -> &'static str {
    match language() {
        Language::English => en,
        Language::Russian => ru,
    }
}

/// How a date's day, month and year are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateFormat {
    /// `20/10/2026`, `20 October 2026`.
    DayMonthYear,
    /// `10/20/2026`, `October 20, 2026`.
    MonthDayYear,
    /// `2026-10-20`.
    YearMonthDay,
}

impl DateFormat {
    pub const ALL: [DateFormat; 3] = [
        DateFormat::DayMonthYear,
        DateFormat::MonthDayYear,
        DateFormat::YearMonthDay,
    ];

    fn numeric(self) -> &'static str {
        match self {
            Self::DayMonthYear => "%d/%m/%Y",
            Self::MonthDayYear => "%m/%d/%Y",
            Self::YearMonthDay => "%Y-%m-%d",
        }
    }
}

const AUTO_FORMAT: u8 = 0;
static FORMAT: AtomicU8 = AtomicU8::new(AUTO_FORMAT);

/// Sets the date format for what follows; none follows the clock: 12-hour is
/// month first.
pub fn set_date_format(format: Option<DateFormat>) {
    let format = format.map_or(AUTO_FORMAT, |format| {
        DateFormat::ALL
            .iter()
            .position(|&f| f == format)
            .unwrap_or(0) as u8
            + 1
    });
    FORMAT.store(format, Ordering::Relaxed);
}

fn format_for(twelve_hour: bool) -> DateFormat {
    match FORMAT.load(Ordering::Relaxed) {
        AUTO_FORMAT if twelve_hour => DateFormat::MonthDayYear,
        AUTO_FORMAT => DateFormat::DayMonthYear,
        chosen => DateFormat::ALL[usize::from(chosen - 1).min(2)],
    }
}

/// Now, in Unix milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The clock time of a Unix time, such as `14:05`.
pub fn time(seconds: u64) -> String {
    time_on(seconds, false)
}

/// The clock time of a Unix time on a 24-hour clock, such as `21:41`, or a 12-hour one,
/// such as `9:41 PM`.
pub fn time_on(seconds: u64, twelve_hour: bool) -> String {
    time_in(&Local, seconds, twelve_hour, false)
}

/// The same with its seconds, such as `21:41:05` or `9:41:05 PM`, when
/// `with_seconds`.
pub fn time_with(seconds: u64, twelve_hour: bool, with_seconds: bool) -> String {
    time_in(&Local, seconds, twelve_hour, with_seconds)
}

/// The calendar date of a Unix time, such as `3 October 2026`; empty when unknown.
pub fn day(seconds: u64) -> String {
    if seconds == 0 {
        return String::new();
    }
    day_in(&Local, seconds, format_for(false), language())
}

/// Full local date and time (`YYYY-MM-DD HH:MM:SS`); empty when `seconds == 0`.
pub fn full_datetime(seconds: u64) -> String {
    if seconds == 0 {
        return String::new();
    }
    full_datetime_in(&Local, seconds)
}

/// Local calendar date (`YYYY-MM-DD`); empty when `seconds == 0`.
pub fn iso_date(seconds: u64) -> String {
    if seconds == 0 {
        return String::new();
    }
    iso_date_in(&Local, seconds)
}

/// Formats `seconds` as `YYYY-MM-DD HH:MM:SS` in `zone`; empty when `seconds == 0`.
pub fn full_datetime_in<Tz: TimeZone>(zone: &Tz, seconds: u64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    if seconds == 0 {
        return String::new();
    }
    at(zone, seconds).format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Formats `seconds` as `YYYY-MM-DD` in `zone`; empty when `seconds == 0`.
pub fn iso_date_in<Tz: TimeZone>(zone: &Tz, seconds: u64) -> String
where
    Tz::Offset: std::fmt::Display,
{
    if seconds == 0 {
        return String::new();
    }
    at(zone, seconds).format("%Y-%m-%d").to_string()
}

fn time_in<Tz: TimeZone>(zone: &Tz, seconds: u64, twelve_hour: bool, with_seconds: bool) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let format = match (twelve_hour, with_seconds) {
        (true, false) => "%-I:%M %p",
        (true, true) => "%-I:%M:%S %p",
        (false, false) => "%H:%M",
        (false, true) => "%H:%M:%S",
    };
    at(zone, seconds).format(format).to_string()
}

/// When a Unix time is from `now`, as Discord's client words an audit log
/// entry's: `Today at 21:41`, `Yesterday at …`, `Last Monday at …` within
/// the week before, `Tomorrow at …` or the weekday within the week after,
/// and its [`day`] beyond.
pub fn calendar(seconds: u64, now: u64, twelve_hour: bool) -> String {
    calendar_in(
        &Local,
        seconds,
        now,
        twelve_hour,
        format_for(twelve_hour),
        language(),
    )
}

fn calendar_in<Tz: TimeZone>(
    zone: &Tz,
    seconds: u64,
    now: u64,
    twelve_hour: bool,
    dates: DateFormat,
    lang: Language,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    near_in(zone, seconds, now, twelve_hour, lang)
        .unwrap_or_else(|| day_in(zone, seconds, dates, lang))
}

/// [`calendar`]'s words within a week of `now`; none beyond.
fn near_in<Tz: TimeZone>(
    zone: &Tz,
    seconds: u64,
    now: u64,
    twelve_hour: bool,
    lang: Language,
) -> Option<String>
where
    Tz::Offset: std::fmt::Display,
{
    let then = at(zone, seconds);
    let days = (then.date_naive() - at(zone, now).date_naive()).num_days();
    let time = time_in(zone, seconds, twelve_hour, false);
    if lang == Language::Russian {
        return Some(match days {
            0 => format!("Сегодня в {time}"),
            -1 => format!("Вчера в {time}"),
            1 => format!("Завтра в {time}"),
            -6..=-2 => format!("В {} в {time}", russian_last_weekday(then.weekday())),
            2..=6 => format!("{} в {time}", russian_weekday(then.weekday())),
            _ => return None,
        });
    }
    Some(match days {
        0 => format!("Today at {time}"),
        -1 => format!("Yesterday at {time}"),
        1 => format!("Tomorrow at {time}"),
        -6..=-2 => format!("Last {} at {time}", then.format("%A")),
        2..=6 => format!("{} at {time}", then.format("%A")),
        _ => return None,
    })
}

/// When a scheduled event runs, from `now`: its start as [`calendar`]
/// words it, but with the time on any day, such as `14 November 2026 at
/// 21:00`, and its end after a dash, as a time on the same day or a
/// day and time on another.
pub fn event(starts: u64, ends: Option<u64>, now: u64, twelve_hour: bool) -> String {
    event_in(
        &Local,
        starts,
        ends,
        now,
        twelve_hour,
        format_for(twelve_hour),
        language(),
    )
}

fn event_in<Tz: TimeZone>(
    zone: &Tz,
    starts: u64,
    ends: Option<u64>,
    now: u64,
    twelve_hour: bool,
    dates: DateFormat,
    lang: Language,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let at_word = match lang {
        Language::English => "at",
        Language::Russian => "в",
    };
    let when = |seconds: u64| {
        near_in(zone, seconds, now, twelve_hour, lang).unwrap_or_else(|| {
            let time = time_in(zone, seconds, twelve_hour, false);
            format!("{} {at_word} {time}", day_in(zone, seconds, dates, lang))
        })
    };
    let start = when(starts);
    match ends.filter(|&ends| ends > starts) {
        Some(ends) if at(zone, ends).date_naive() == at(zone, starts).date_naive() => {
            format!("{start} – {}", time_in(zone, ends, twelve_hour, false))
        }
        Some(ends) => format!("{start} – {}", when(ends)),
        None => start,
    }
}

/// When a message was sent, as Discord's client stamps it from `now`: its
/// time today, such as `21:41`, `Yesterday at …` or `Tomorrow at …`, and
/// the date before the time on other days, `20/10/2026 21:41` on a 24-hour
/// clock and `10/20/2026 9:41 PM` on a 12-hour one, as British and American
/// English write it, unless a date format is chosen.
pub fn sent(seconds: u64, now: u64, twelve_hour: bool, with_seconds: bool) -> String {
    sent_in(
        &Local,
        seconds,
        now,
        twelve_hour,
        with_seconds,
        format_for(twelve_hour),
        language(),
    )
}

fn sent_in<Tz: TimeZone>(
    zone: &Tz,
    seconds: u64,
    now: u64,
    twelve_hour: bool,
    with_seconds: bool,
    dates: DateFormat,
    lang: Language,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let then = at(zone, seconds);
    let days = (then.date_naive() - at(zone, now).date_naive()).num_days();
    let time = time_in(zone, seconds, twelve_hour, with_seconds);
    let (yesterday, tomorrow) = match lang {
        Language::English => ("Yesterday at", "Tomorrow at"),
        Language::Russian => ("Вчера в", "Завтра в"),
    };
    match days {
        0 => time,
        -1 => format!("{yesterday} {time}"),
        1 => format!("{tomorrow} {time}"),
        _ => format!("{} {time}", then.format(dates.numeric())),
    }
}

/// The local calendar date of a Unix time, which [`day`] names; none when unknown.
pub fn date(seconds: u64) -> Option<chrono::NaiveDate> {
    (seconds != 0).then(|| at(&Local, seconds).date_naive())
}

fn day_in<Tz: TimeZone>(zone: &Tz, seconds: u64, dates: DateFormat, lang: Language) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let then = at(zone, seconds);
    if lang == Language::Russian && dates != DateFormat::YearMonthDay {
        return format!(
            "{} {} {}",
            then.day(),
            russian_month(then.month()),
            then.year()
        );
    }
    let format = match dates {
        DateFormat::DayMonthYear => "%-d %B %Y",
        DateFormat::MonthDayYear => "%B %-d, %Y",
        DateFormat::YearMonthDay => "%Y-%m-%d",
    };
    then.format(format).to_string()
}

const fn russian_month(month: u32) -> &'static str {
    match month {
        1 => "января",
        2 => "февраля",
        3 => "марта",
        4 => "апреля",
        5 => "мая",
        6 => "июня",
        7 => "июля",
        8 => "августа",
        9 => "сентября",
        10 => "октября",
        11 => "ноября",
        _ => "декабря",
    }
}

const fn russian_weekday(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "Понедельник",
        Weekday::Tue => "Вторник",
        Weekday::Wed => "Среда",
        Weekday::Thu => "Четверг",
        Weekday::Fri => "Пятница",
        Weekday::Sat => "Суббота",
        Weekday::Sun => "Воскресенье",
    }
}

const fn russian_last_weekday(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "прошлый понедельник",
        Weekday::Tue => "прошлый вторник",
        Weekday::Wed => "прошлую среду",
        Weekday::Thu => "прошлый четверг",
        Weekday::Fri => "прошлую пятницу",
        Weekday::Sat => "прошлую субботу",
        Weekday::Sun => "прошлое воскресенье",
    }
}

fn at<Tz: TimeZone>(zone: &Tz, seconds: u64) -> DateTime<Tz> {
    let utc =
        DateTime::from_timestamp(i64::try_from(seconds).unwrap_or(i64::MAX), 0).unwrap_or_default();
    utc.with_timezone(zone)
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    #[test]
    fn times_and_days_follow_the_time_zone() {
        // 2026-10-06 23:30 UTC.
        let seconds = 1_791_329_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(time_in(&utc, seconds, false, false), "23:30");
        assert_eq!(time_in(&utc, seconds, true, false), "11:30 PM");
        assert_eq!(time_in(&utc, seconds + 5, false, true), "23:30:05");
        assert_eq!(time_in(&utc, seconds + 5, true, true), "11:30:05 PM");
        assert_eq!(
            day_in(&utc, seconds, DateFormat::DayMonthYear, Language::English),
            "6 October 2026"
        );
        assert_eq!(time_in(&plus_two, seconds, false, false), "01:30");
        assert_eq!(time_in(&plus_two, seconds, true, false), "1:30 AM");
        assert_eq!(
            day_in(
                &plus_two,
                seconds,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "7 October 2026"
        );
        assert_eq!(day(0), "");
        assert_eq!(full_datetime(0), "");
        assert_eq!(iso_date(0), "");
        assert_eq!(full_datetime_in(&utc, seconds + 5), "2026-10-06 23:30:05");
        assert_eq!(iso_date_in(&utc, seconds + 5), "2026-10-06");
        assert_eq!(
            full_datetime_in(&plus_two, seconds + 5),
            "2026-10-07 01:30:05"
        );
        assert_eq!(iso_date_in(&plus_two, seconds + 5), "2026-10-07");
    }

    #[test]
    fn calendar_times_count_days_as_discords_client_does() {
        // Tuesday 2026-10-06 23:30 UTC.
        let now = 1_791_329_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let day = 86_400;
        assert_eq!(
            calendar_in(
                &utc,
                now - 60,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Today at 23:29"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now - day,
                now,
                true,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Yesterday at 11:30 PM"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now - 6 * day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Last Wednesday at 23:30"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now - 7 * day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "29 September 2026"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now + day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Tomorrow at 23:30"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now + 4 * day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Saturday at 23:30"
        );
    }

    #[test]
    fn event_times_give_the_time_on_any_day_and_the_end() {
        // Tuesday 2026-10-06 23:30 UTC.
        let now = 1_791_329_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let (hour, day) = (3_600, 86_400);
        assert_eq!(
            event_in(
                &utc,
                now + day,
                None,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Tomorrow at 23:30"
        );
        assert_eq!(
            event_in(
                &utc,
                now + 10 * day,
                None,
                now,
                true,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "16 October 2026 at 11:30 PM",
            "a week away or more still says when"
        );
        let starts = now + 10 * day - 2 * hour;
        assert_eq!(
            event_in(
                &utc,
                starts,
                Some(starts + hour),
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "16 October 2026 at 21:30 – 22:30"
        );
        assert_eq!(
            event_in(
                &utc,
                now + day,
                Some(now + day + hour),
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Tomorrow at 23:30 – Thursday at 00:30",
            "an end on another day says which"
        );
        assert_eq!(
            event_in(
                &utc,
                now + day,
                Some(now + day),
                now,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Tomorrow at 23:30"
        );
    }

    #[test]
    fn sent_times_show_the_date_on_other_days_as_discords_client_does() {
        // Tuesday 2026-10-06 23:30 UTC.
        let now = 1_791_329_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let day = 86_400;
        assert_eq!(
            sent_in(
                &utc,
                now - 60,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "23:29"
        );
        assert_eq!(
            sent_in(
                &utc,
                now - 55,
                now,
                true,
                true,
                DateFormat::MonthDayYear,
                Language::English
            ),
            "11:29:05 PM"
        );
        assert_eq!(
            sent_in(
                &utc,
                now - day,
                now,
                true,
                false,
                DateFormat::MonthDayYear,
                Language::English
            ),
            "Yesterday at 11:30 PM"
        );
        assert_eq!(
            sent_in(
                &utc,
                now - 2 * day,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "04/10/2026 23:30"
        );
        assert_eq!(
            sent_in(
                &utc,
                now - 2 * day,
                now,
                true,
                false,
                DateFormat::MonthDayYear,
                Language::English
            ),
            "10/04/2026 11:30 PM"
        );
        assert_eq!(
            sent_in(
                &utc,
                now + day,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Tomorrow at 23:30"
        );
        // Days turn at local midnight: two hours east, two hours ago was yesterday.
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(
            sent_in(
                &utc,
                now - 7200,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "21:30"
        );
        assert_eq!(
            sent_in(
                &plus_two,
                now - 7200,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::English
            ),
            "Yesterday at 23:30"
        );
    }

    #[test]
    fn dates_follow_the_chosen_format() {
        // Tuesday 2026-10-06 23:30 UTC.
        let now = 1_791_329_400;
        let then = now - 2 * 86_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let sent = |dates| sent_in(&utc, then, now, false, false, dates, Language::English);
        assert_eq!(sent(DateFormat::DayMonthYear), "04/10/2026 23:30");
        assert_eq!(sent(DateFormat::MonthDayYear), "10/04/2026 23:30");
        assert_eq!(sent(DateFormat::YearMonthDay), "2026-10-04 23:30");
        assert_eq!(
            day_in(&utc, then, DateFormat::MonthDayYear, Language::English),
            "October 4, 2026"
        );
        assert_eq!(
            day_in(&utc, then, DateFormat::YearMonthDay, Language::English),
            "2026-10-04"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now - 9 * 86_400,
                now,
                false,
                DateFormat::YearMonthDay,
                Language::English
            ),
            "2026-09-27"
        );
        // Five and a half hours east, the half hour carries into the next day.
        let india = FixedOffset::east_opt(330 * 60).unwrap();
        assert_eq!(
            sent_in(
                &india,
                then,
                now,
                false,
                false,
                DateFormat::YearMonthDay,
                Language::English
            ),
            "2026-10-05 05:00"
        );
    }

    #[test]
    fn russian_dates_and_relative_times_localize_cleanly() {
        // Tuesday 2026-10-06 23:30 UTC.
        let now = 1_791_329_400;
        let utc = FixedOffset::east_opt(0).unwrap();
        let day = 86_400;
        assert_eq!(
            sent_in(
                &utc,
                now - day,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::Russian
            ),
            "Вчера в 23:30"
        );
        assert_eq!(
            sent_in(
                &utc,
                now + day,
                now,
                false,
                false,
                DateFormat::DayMonthYear,
                Language::Russian
            ),
            "Завтра в 23:30"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::Russian
            ),
            "Сегодня в 23:30"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now - 3 * day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::Russian
            ),
            "В прошлую субботу в 23:30"
        );
        assert_eq!(
            calendar_in(
                &utc,
                now + 3 * day,
                now,
                false,
                DateFormat::DayMonthYear,
                Language::Russian
            ),
            "Пятница в 23:30"
        );
        assert_eq!(
            day_in(&utc, now, DateFormat::DayMonthYear, Language::Russian),
            "6 октября 2026"
        );
        assert_eq!(
            day_in(&utc, now, DateFormat::YearMonthDay, Language::Russian),
            "2026-10-06"
        );
    }
}
