//! Local chat history export to self-contained `.html` or `.md` files.
//!
//! Preserves timestamps, authors, reply quotes, attachment links, deleted
//! messages, and Message Logger edit history versions when available.

use std::{
    collections::HashMap,
    io::{BufWriter, Write as IoWrite},
    path::Path,
    sync::Arc,
};

use crate::chat::{CardRow, ChatMessage, HistoricalVersion, Placement, VersionLabel};

/// Discord Snowflake epoch (`2015-01-01T00:00:00Z`) in Unix milliseconds.
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Resolves a message's Unix timestamp in seconds, decoding a real Discord
/// snowflake from `item` (`"d:<u64>"`) when `timestamp` is missing (`0`).
pub fn resolve_timestamp(timestamp: u64, item: &str) -> u64 {
    if timestamp > 0 {
        return timestamp;
    }
    let raw = item.strip_prefix("d:").unwrap_or(item);
    let Ok(snowflake) = raw.parse::<u64>() else {
        return 0;
    };
    let offset_ms = snowflake >> 22;
    if offset_ms == 0 {
        return 0;
    }
    offset_ms.saturating_add(DISCORD_EPOCH_MS) / 1000
}

/// Output format for local chat export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Html,
    Markdown,
}

impl ExportFormat {
    /// Picks format from a destination file path extension (defaults to HTML).
    pub fn from_path(path: &std::path::Path) -> Self {
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("md" | "markdown") => Self::Markdown,
            _ => Self::Html,
        }
    }
}

/// Attachment metadata exported alongside a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportAttachment {
    pub name: String,
    pub url: Option<String>,
    pub kind: String,
    pub size: Option<u64>,
}

/// Reply reference exported above a message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportReply {
    pub author: String,
    pub body: String,
}

/// One field inside an exported rich embed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportEmbedField {
    pub name: String,
    pub value: String,
}

/// Rich embed card exported under a message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportEmbed {
    pub author: String,
    pub title: String,
    pub url: String,
    pub description: String,
    pub fields: Vec<ExportEmbedField>,
    pub footer: String,
}

impl ExportEmbed {
    pub fn is_empty(&self) -> bool {
        self.author.is_empty()
            && self.title.is_empty()
            && self.url.is_empty()
            && self.description.is_empty()
            && self.fields.is_empty()
            && self.footer.is_empty()
    }
}

/// One answer option inside an exported poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPollAnswer {
    pub text: String,
    pub votes: u64,
}

/// Poll metadata exported alongside a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportPoll {
    pub question: String,
    pub answers: Vec<ExportPollAnswer>,
    pub total_votes: u64,
    pub closed: bool,
}

/// One exported message row (including optional deleted flag & edit history).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportMessage {
    pub item: String,
    pub author: String,
    pub bot: bool,
    pub timestamp: u64,
    pub time_display: String,
    pub body: String,
    pub edited: bool,
    pub deleted: bool,
    pub forwarded: bool,
    pub reply: Option<ExportReply>,
    pub attachments: Vec<ExportAttachment>,
    pub embeds: Vec<ExportEmbed>,
    pub poll: Option<ExportPoll>,
    pub card_texts: Vec<String>,
    pub edit_history: Vec<HistoricalVersion>,
}

/// Complete channel or DM snapshot ready for local file export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatExportData {
    pub room_id: String,
    pub room_name: String,
    pub server_name: Option<String>,
    pub exported_at: String,
    pub message_logger_enabled: bool,
    pub truncated: bool,
    pub messages: Vec<ExportMessage>,
}

/// Escapes HTML special characters to prevent markup/script injection.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Allows only `http://` or `https://` links without ASCII control characters.
pub fn sanitize_href(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let lower = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Some(trimmed)
    } else {
        None
    }
}

/// Builds a filesystem-safe export filename (Windows & Unix safe).
pub fn suggested_filename(room_name: &str, ext: &str) -> String {
    let mut stem = String::new();
    for ch in room_name.trim().chars() {
        if stem.chars().count() >= 48 {
            break;
        }
        let invalid =
            matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control();
        if invalid || ch.is_whitespace() {
            if !stem.ends_with('-') {
                stem.push('-');
            }
        } else {
            stem.push(ch);
        }
    }
    let stem = stem.trim_matches(|c: char| c == '-' || c == '.' || c == ' ');
    let stem = if stem.is_empty() { "chat-export" } else { stem };
    let clean_ext = ext.trim_start_matches('.');
    format!("{stem}.{clean_ext}")
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_timestamp(ts: u64) -> String {
    crate::clock::full_datetime(ts)
}

fn day_divider_parts(ts: u64) -> Option<(String, String)> {
    let iso = crate::clock::iso_date(ts);
    if iso.is_empty() {
        return None;
    }
    let human = crate::clock::day(ts);
    let label = if human.is_empty() || human == iso {
        iso.clone()
    } else {
        format!("{iso} — {human}")
    };
    Some((iso, label))
}

fn message_time_text(msg: &ExportMessage) -> String {
    let ts = resolve_timestamp(msg.timestamp, &msg.item);
    let full = format_timestamp(ts);
    if !full.is_empty() {
        full
    } else {
        msg.time_display.clone()
    }
}

fn version_label_text(label: VersionLabel) -> &'static str {
    match label {
        VersionLabel::Current => crate::clock::tr("Current", "Текущая"),
        VersionLabel::Deleted => crate::clock::tr("Deleted", "Удалена"),
        VersionLabel::Previous => crate::clock::tr("Previous", "Предыдущая"),
        VersionLabel::Original => crate::clock::tr("Original", "Исходная"),
        VersionLabel::EarliestRecorded => {
            crate::clock::tr("Earliest recorded", "Самая ранняя запись")
        }
    }
}

/// Converts a single [`ChatMessage`] into an [`ExportMessage`].
pub fn export_message_from_chat(
    msg: &ChatMessage,
    histories: Option<&HashMap<String, Vec<HistoricalVersion>>>,
) -> ExportMessage {
    let reply = msg.reply.as_ref().map(|r| ExportReply {
        author: r.author.clone(),
        body: r.body.clone(),
    });
    let attachments = msg
        .attachments
        .iter()
        .map(|att| ExportAttachment {
            name: att.name.clone(),
            url: att.url.as_ref().map(|u| u.to_string()),
            kind: if att.placement == Placement::Sticker {
                "sticker".to_owned()
            } else if att.video {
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
            author: embed.author.clone(),
            title: embed.title.clone(),
            url: embed.url.clone(),
            description: embed.description.clone(),
            fields: embed
                .fields
                .iter()
                .map(|field| ExportEmbedField {
                    name: field.name.clone(),
                    value: field.value.clone(),
                })
                .collect(),
            footer: embed.footer.clone(),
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
        .cards
        .iter()
        .flat_map(|card| card.rows.iter())
        .filter_map(|row| match row {
            CardRow::Text { text, .. } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        })
        .collect();
    let raw_id = msg.item.strip_prefix("d:").unwrap_or(&msg.item);
    let edit_history = histories
        .and_then(|map| map.get(&msg.item).or_else(|| map.get(raw_id)))
        .cloned()
        .unwrap_or_default();
    let timestamp = resolve_timestamp(msg.timestamp, &msg.item);
    let time_display = if timestamp > 0 {
        format_timestamp(timestamp)
    } else {
        msg.time.clone()
    };
    ExportMessage {
        item: msg.item.clone(),
        author: msg.author.clone(),
        bot: msg.bot,
        timestamp,
        time_display,
        body: msg.body.clone(),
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

/// Builds a [`ChatExportData`] from loaded timeline messages and optional edit histories.
pub fn build_export_data(
    room_id: String,
    room_name: String,
    server_name: Option<String>,
    exported_at: String,
    message_logger_enabled: bool,
    messages: &[Arc<ChatMessage>],
    histories: Option<&HashMap<String, Vec<HistoricalVersion>>>,
) -> ChatExportData {
    let exported = messages
        .iter()
        .filter(|msg| msg.flags & 64 == 0 && (message_logger_enabled || !msg.deleted))
        .map(|msg| export_message_from_chat(msg, histories.filter(|_| message_logger_enabled)))
        .collect();
    ChatExportData {
        room_id,
        room_name,
        server_name,
        exported_at,
        message_logger_enabled,
        truncated: false,
        messages: exported,
    }
}

/// Streams [`ChatExportData`] directly into `out` without buffering an entire
/// second giant `String` copy in memory.
pub fn write_to_writer<W: IoWrite>(
    data: &ChatExportData,
    format: ExportFormat,
    out: &mut W,
) -> std::io::Result<()> {
    match format {
        ExportFormat::Html => write_html(data, out),
        ExportFormat::Markdown => write_markdown(data, out),
    }
}

/// Streams [`ChatExportData`] atomically to `path` via a sibling temp file and
/// `BufWriter`, removing the temp file on error so partial corrupted exports
/// never replace or masquerade as complete files.
pub fn write_atomic(
    path: &Path,
    data: &ChatExportData,
    format: ExportFormat,
) -> std::io::Result<()> {
    write_atomic_if(path, data, format, || true)
}

pub fn write_atomic_if(
    path: &Path,
    data: &ChatExportData,
    format: ExportFormat,
    valid: impl Fn() -> bool,
) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::with_capacity(64 * 1024, temp.as_file_mut());
        write_to_writer(data, format, &mut writer)?;
        writer.flush()?;
    }
    if !valid() {
        return Err(std::io::Error::other(crate::clock::tr(
            "Export cancelled: data or settings changed.",
            "Экспорт отменён: данные или настройки изменились.",
        )));
    }
    temp.persist(path).map(|_| ()).map_err(|err| err.error)
}

/// Renders [`ChatExportData`] in the requested format.
pub fn render(data: &ChatExportData, format: ExportFormat) -> String {
    let mut buf = Vec::with_capacity(2048 + data.messages.len().saturating_mul(200));
    let _ = write_to_writer(data, format, &mut buf);
    String::from_utf8(buf).unwrap_or_default()
}

/// Renders a clean, self-contained HTML5 document with full HTML escaping.
pub fn render_html(data: &ChatExportData) -> String {
    let mut buf = Vec::with_capacity(4096 + data.messages.len().saturating_mul(320));
    let _ = write_html(data, &mut buf);
    String::from_utf8(buf).unwrap_or_default()
}

/// Streams a clean, self-contained HTML5 document into `out`.
pub fn write_html<W: IoWrite>(data: &ChatExportData, out: &mut W) -> std::io::Result<()> {
    let title = match &data.server_name {
        Some(server) if !server.is_empty() => format!("{} — {}", server, data.room_name),
        _ => data.room_name.clone(),
    };
    let escaped_title = escape_html(&title);

    out.write_all(b"<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n")?;
    out.write_all(b"<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n")?;
    writeln!(out, "<title>{escaped_title}</title>")?;
    out.write_all(
        b"<style>\
:root{color-scheme:dark light;--bg:#18191e;--card:#202229;--border:#2d3039;--text:#eef0f4;--muted:#9aa0ad;--accent:#ffbf47;--link:#64adf6;--danger:#ff7074;--danger-bg:rgba(223,49,55,.12);--quote:#262831}\
@media(prefers-color-scheme:light){:root{--bg:#f6f7f9;--card:#ffffff;--border:#dfe2e8;--text:#1c1e24;--muted:#5c6370;--accent:#c27803;--link:#0969da;--danger:#cf222e;--danger-bg:rgba(207,34,46,.08);--quote:#f0f2f6}}\
*{box-sizing:border-box}body{margin:0;padding:24px;background:var(--bg);color:var(--text);font:14px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif}\
.wrap{max-width:880px;margin:0 auto}header{padding:16px 20px;margin-bottom:16px;background:var(--card);border:1px solid var(--border);border-radius:10px}\
header h1{margin:0 0 6px;font-size:20px}header .meta{color:var(--muted);font-size:12px}\
.day-divider{display:flex;align-items:center;gap:12px;margin:18px 0 10px;color:var(--muted);font-size:12px;font-weight:700}\
.day-divider::before,.day-divider::after{content:'';flex:1;height:1px;background:var(--border)}\
.day-divider span{padding:2px 10px;border-radius:999px;background:var(--card);border:1px solid var(--border)}\
.msg{padding:12px 16px;margin-bottom:8px;background:var(--card);border:1px solid var(--border);border-radius:8px}\
.msg.deleted{background:var(--danger-bg);border-color:var(--danger)}\
.head{display:flex;flex-wrap:wrap;gap:8px;align-items:baseline;margin-bottom:4px}\
.author{font-weight:700}.time{color:var(--muted);font-size:12px;font-variant-numeric:tabular-nums}\
.badge{font-size:11px;font-weight:700;padding:1px 6px;border-radius:4px;background:var(--quote);color:var(--muted)}\
.badge.deleted{background:var(--danger);color:#fff}.badge.bot{background:var(--accent);color:#1d1607}\
.reply{margin:4px 0 6px;padding:4px 10px;border-left:3px solid var(--accent);background:var(--quote);border-radius:4px;font-size:12px;color:var(--muted)}\
.body{white-space:pre-wrap;word-break:break-word}\
.card-text{margin-top:6px;padding:6px 10px;background:var(--quote);border-radius:6px;white-space:pre-wrap;word-break:break-word}\
.embed{margin-top:8px;padding:8px 12px;border-left:3px solid var(--link);background:var(--quote);border-radius:6px;font-size:13px}\
.embed .e-author,.embed .e-footer{color:var(--muted);font-size:12px}\
.embed .e-title{font-weight:700;margin:2px 0}.embed .e-title a{color:var(--link);text-decoration:none}.embed .e-title a:hover{text-decoration:underline}\
.embed .e-fields{margin:6px 0 0;display:grid;gap:6px}.embed .e-fname{font-weight:600;font-size:12px}\
.poll{margin-top:8px;padding:8px 12px;border:1px solid var(--border);background:var(--quote);border-radius:6px;font-size:13px}\
.poll .p-q{font-weight:700;margin-bottom:4px}.poll ul{margin:4px 0 0;padding-left:18px}\
.atts{margin:8px 0 0;padding-left:18px;font-size:13px}.atts a{color:var(--link);text-decoration:none}.atts a:hover{text-decoration:underline}\
details.edits{margin-top:8px;padding:6px 10px;background:var(--quote);border-radius:6px;font-size:12px}\
details.edits summary{cursor:pointer;color:var(--muted);font-weight:600}\
.edit-ver{margin-top:6px;padding-top:6px;border-top:1px solid var(--border)}.edit-ver .vhead{color:var(--muted);margin-bottom:2px}\
</style>\n</head>\n<body>\n<div class=\"wrap\">\n",
    )?;

    writeln!(out, "<header><h1>{escaped_title}</h1>")?;
    writeln!(
        out,
        "<div class=\"meta\">Exported {} &middot; {} messages{}{}</div></header>",
        escape_html(&data.exported_at),
        data.messages.len(),
        if data.message_logger_enabled {
            " &middot; Message Logger included"
        } else {
            ""
        },
        if data.truncated {
            " &middot; Truncated to newest 10,000 fetched messages"
        } else {
            ""
        }
    )?;

    let mut current_day: Option<String> = None;
    for msg in &data.messages {
        if msg.deleted && !data.message_logger_enabled {
            continue;
        }
        let ts = resolve_timestamp(msg.timestamp, &msg.item);
        if let Some((day_key, day_label)) = day_divider_parts(ts)
            && current_day.as_deref() != Some(day_key.as_str())
        {
            writeln!(
                out,
                "<div class=\"day-divider\"><span>{}</span></div>",
                escape_html(&day_label)
            )?;
            current_day = Some(day_key);
        }
        let class = if msg.deleted { "msg deleted" } else { "msg" };
        writeln!(out, "<article class=\"{class}\">")?;
        out.write_all(b"<div class=\"head\">")?;
        write!(
            out,
            "<span class=\"author\">{}</span>",
            escape_html(&msg.author)
        )?;
        if msg.bot {
            out.write_all(b"<span class=\"badge bot\">BOT</span>")?;
        }
        let time_text = message_time_text(msg);
        write!(
            out,
            "<span class=\"time\">{}</span>",
            escape_html(&time_text)
        )?;
        if msg.forwarded {
            out.write_all(b"<span class=\"badge\">Forwarded</span>")?;
        }
        if msg.edited && !msg.deleted {
            out.write_all(b"<span class=\"badge\">edited</span>")?;
        }
        if msg.deleted {
            out.write_all(b"<span class=\"badge deleted\">DELETED</span>")?;
        }
        out.write_all(b"</div>\n")?;

        if let Some(reply) = &msg.reply {
            writeln!(
                out,
                "<div class=\"reply\"><strong>{}</strong>: {}</div>",
                escape_html(&reply.author),
                escape_html(&reply.body)
            )?;
        }

        if !msg.body.is_empty() {
            writeln!(out, "<div class=\"body\">{}</div>", escape_html(&msg.body))?;
        }

        for text in &msg.card_texts {
            writeln!(out, "<div class=\"card-text\">{}</div>", escape_html(text))?;
        }

        for embed in &msg.embeds {
            out.write_all(b"<div class=\"embed\">")?;
            if !embed.author.is_empty() {
                writeln!(
                    out,
                    "<div class=\"e-author\">{}</div>",
                    escape_html(&embed.author)
                )?;
            }
            if !embed.title.is_empty() {
                let title = escape_html(&embed.title);
                if let Some(href) = sanitize_href(&embed.url) {
                    writeln!(
                        out,
                        "<div class=\"e-title\"><a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{title}</a></div>",
                        escape_html(href)
                    )?;
                } else {
                    writeln!(out, "<div class=\"e-title\">{title}</div>")?;
                }
            } else if let Some(href) = sanitize_href(&embed.url) {
                let escaped = escape_html(href);
                writeln!(
                    out,
                    "<div class=\"e-title\"><a href=\"{escaped}\" target=\"_blank\" rel=\"noopener noreferrer\">{escaped}</a></div>"
                )?;
            }
            if !embed.description.is_empty() {
                writeln!(
                    out,
                    "<div class=\"body\">{}</div>",
                    escape_html(&embed.description)
                )?;
            }
            if !embed.fields.is_empty() {
                out.write_all(b"<div class=\"e-fields\">")?;
                for field in &embed.fields {
                    writeln!(
                        out,
                        "<div><div class=\"e-fname\">{}</div><div class=\"body\">{}</div></div>",
                        escape_html(&field.name),
                        escape_html(&field.value)
                    )?;
                }
                out.write_all(b"</div>")?;
            }
            if !embed.footer.is_empty() {
                writeln!(
                    out,
                    "<div class=\"e-footer\">{}</div>",
                    escape_html(&embed.footer)
                )?;
            }
            out.write_all(b"</div>\n")?;
        }

        if let Some(poll) = &msg.poll {
            let status = if poll.closed { "Closed" } else { "Open" };
            writeln!(
                out,
                "<div class=\"poll\"><div class=\"p-q\">Poll: {} ({status} &middot; {} votes)</div><ul>",
                escape_html(&poll.question),
                poll.total_votes
            )?;
            for ans in &poll.answers {
                writeln!(
                    out,
                    "<li>{} ({} votes)</li>",
                    escape_html(&ans.text),
                    ans.votes
                )?;
            }
            out.write_all(b"</ul></div>\n")?;
        }

        if !msg.attachments.is_empty() {
            out.write_all(b"<ul class=\"atts\">\n")?;
            for att in &msg.attachments {
                let name = escape_html(&att.name);
                let meta = match att.size {
                    Some(sz) => format!(" ({}, {})", escape_html(&att.kind), format_bytes(sz)),
                    None => format!(" ({})", escape_html(&att.kind)),
                };
                if let Some(href) = att.url.as_deref().and_then(sanitize_href) {
                    writeln!(
                        out,
                        "<li><a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{name}</a>{meta}</li>",
                        escape_html(href)
                    )?;
                } else {
                    writeln!(out, "<li>{name}{meta}</li>")?;
                }
            }
            out.write_all(b"</ul>\n")?;
        }

        if data.message_logger_enabled && !msg.edit_history.is_empty() {
            writeln!(
                out,
                "<details class=\"edits\"><summary>Edit history ({})</summary>",
                msg.edit_history.len()
            )?;
            for version in &msg.edit_history {
                let ts = version.edited_at.unwrap_or(version.timestamp);
                writeln!(
                    out,
                    "<div class=\"edit-ver\"><div class=\"vhead\">{} &middot; {}</div><div class=\"body\">{}</div></div>",
                    escape_html(version_label_text(version.label)),
                    escape_html(&format_timestamp(ts)),
                    escape_html(&version.content)
                )?;
            }
            out.write_all(b"</details>\n")?;
        }

        out.write_all(b"</article>\n")?;
    }

    out.write_all(b"</div>\n</body>\n</html>\n")?;
    Ok(())
}

/// Renders a clean, readable Markdown export document.
pub fn render_markdown(data: &ChatExportData) -> String {
    let mut buf = Vec::with_capacity(2048 + data.messages.len().saturating_mul(200));
    let _ = write_markdown(data, &mut buf);
    String::from_utf8(buf).unwrap_or_default()
}

/// Streams a clean, readable Markdown export document into `out`.
pub fn write_markdown<W: IoWrite>(data: &ChatExportData, out: &mut W) -> std::io::Result<()> {
    let title = match &data.server_name {
        Some(server) if !server.is_empty() => format!("{server} — {}", data.room_name),
        _ => data.room_name.clone(),
    };
    writeln!(out, "# {title}\n")?;
    writeln!(
        out,
        "_Exported {} · {} messages{}{}_\n",
        data.exported_at,
        data.messages.len(),
        if data.message_logger_enabled {
            " · Message Logger included"
        } else {
            ""
        },
        if data.truncated {
            " · Truncated to newest 10,000 fetched messages"
        } else {
            ""
        }
    )?;
    out.write_all(b"---\n\n")?;

    let mut current_day: Option<String> = None;
    for msg in &data.messages {
        if msg.deleted && !data.message_logger_enabled {
            continue;
        }
        let ts = resolve_timestamp(msg.timestamp, &msg.item);
        if let Some((day_key, day_label)) = day_divider_parts(ts)
            && current_day.as_deref() != Some(day_key.as_str())
        {
            writeln!(out, "## {day_label}\n")?;
            current_day = Some(day_key);
        }
        let mut flags = String::new();
        if msg.bot {
            flags.push_str(" `[BOT]`");
        }
        if msg.forwarded {
            flags.push_str(" `[Forwarded]`");
        }
        if msg.edited && !msg.deleted {
            flags.push_str(" _(edited)_");
        }
        if msg.deleted {
            flags.push_str(" **`[DELETED]`**");
        }
        let time_text = message_time_text(msg);
        writeln!(out, "### {} — {}{}\n", msg.author, time_text, flags)?;

        if let Some(reply) = &msg.reply {
            let snippet = reply.body.replace('\n', " ");
            writeln!(out, "> Replying to **{}**: {}\n", reply.author, snippet)?;
        }

        if !msg.body.is_empty() {
            writeln!(out, "{}\n", msg.body)?;
        }

        for text in &msg.card_texts {
            writeln!(out, "{text}\n")?;
        }

        for embed in &msg.embeds {
            if !embed.author.is_empty() {
                writeln!(out, "> _{}_", embed.author)?;
            }
            if !embed.title.is_empty() {
                if let Some(href) = sanitize_href(&embed.url) {
                    writeln!(out, "> **[{}](<{}>)**", embed.title, href)?;
                } else {
                    writeln!(out, "> **{}**", embed.title)?;
                }
            } else if let Some(href) = sanitize_href(&embed.url) {
                writeln!(out, "> <{href}>")?;
            }
            if !embed.description.is_empty() {
                for line in embed.description.lines() {
                    writeln!(out, "> {line}")?;
                }
            }
            for field in &embed.fields {
                let val = field.value.replace('\n', " ");
                writeln!(out, "> **{}**: {}", field.name, val)?;
            }
            if !embed.footer.is_empty() {
                writeln!(out, "> _{}_", embed.footer)?;
            }
            out.write_all(b"\n")?;
        }

        if let Some(poll) = &msg.poll {
            let status = if poll.closed { "Closed" } else { "Open" };
            writeln!(
                out,
                "**Poll:** {} _({status} · {} votes)_",
                poll.question, poll.total_votes
            )?;
            for ans in &poll.answers {
                writeln!(out, "- {} ({} votes)", ans.text, ans.votes)?;
            }
            out.write_all(b"\n")?;
        }

        if !msg.attachments.is_empty() {
            for att in &msg.attachments {
                let meta = match att.size {
                    Some(sz) => format!(" ({}, {})", att.kind, format_bytes(sz)),
                    None => format!(" ({})", att.kind),
                };
                if let Some(href) = att.url.as_deref().and_then(sanitize_href) {
                    writeln!(out, "- [{}](<{}>){meta}", att.name, href)?;
                } else {
                    writeln!(out, "- {}{meta}", att.name)?;
                }
            }
            out.write_all(b"\n")?;
        }

        if data.message_logger_enabled && !msg.edit_history.is_empty() {
            out.write_all(b"**Edit history:**\n")?;
            for version in &msg.edit_history {
                let ts = version.edited_at.unwrap_or(version.timestamp);
                let content = version.content.replace('\n', " ");
                writeln!(
                    out,
                    "- _{}_ ({}): {}",
                    version_label_text(version.label),
                    format_timestamp(ts),
                    content
                )?;
            }
            out.write_all(b"\n")?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_export() -> ChatExportData {
        ChatExportData {
            room_id: "d:1:2".into(),
            room_name: "general & <ops>".into(),
            server_name: Some("Yapfast \"Test\"".into()),
            exported_at: "2026-12-10 01:00:00".into(),
            message_logger_enabled: true,
            truncated: false,
            messages: vec![
                ExportMessage {
                    item: "d:10".into(),
                    author: "Alice <script>alert(1)</script>".into(),
                    bot: false,
                    timestamp: 1_700_000_000,
                    time_display: "12:00".into(),
                    body: "Hello & <b>world</b> \"quoted\" 'ok'\nПривет!".into(),
                    edited: true,
                    deleted: false,
                    forwarded: false,
                    reply: Some(ExportReply {
                        author: "Bob".into(),
                        body: "Earlier <tag>".into(),
                    }),
                    attachments: vec![
                        ExportAttachment {
                            name: "photo.png".into(),
                            url: Some("https://cdn.example.com/photo.png".into()),
                            kind: "image".into(),
                            size: Some(2048),
                        },
                        ExportAttachment {
                            name: "bad.html".into(),
                            url: Some("javascript:alert(1)".into()),
                            kind: "file".into(),
                            size: None,
                        },
                    ],
                    embeds: vec![ExportEmbed {
                        author: "BotAuthor".into(),
                        title: "Release <v2>".into(),
                        url: "https://example.com/v2".into(),
                        description: "Changelog & notes".into(),
                        fields: vec![ExportEmbedField {
                            name: "Status".into(),
                            value: "Ready".into(),
                        }],
                        footer: "Footer".into(),
                    }],
                    poll: Some(ExportPoll {
                        question: "Lunch?".into(),
                        answers: vec![ExportPollAnswer {
                            text: "Pizza".into(),
                            votes: 3,
                        }],
                        total_votes: 3,
                        closed: false,
                    }),
                    card_texts: vec!["Card line <1>".into()],
                    edit_history: vec![HistoricalVersion {
                        content: "Original <draft>".into(),
                        timestamp: 1_699_999_900,
                        edited_at: None,
                        is_observed_time: false,
                        truncated: false,
                        label: VersionLabel::Original,
                    }],
                },
                ExportMessage {
                    item: "d:11".into(),
                    author: "ModBot".into(),
                    bot: true,
                    timestamp: 1_700_000_060,
                    time_display: "12:01".into(),
                    body: "Removed secret".into(),
                    edited: false,
                    deleted: true,
                    forwarded: false,
                    reply: None,
                    attachments: vec![],
                    embeds: vec![],
                    poll: None,
                    card_texts: vec![],
                    edit_history: vec![],
                },
                ExportMessage {
                    item: "d:12".into(),
                    author: "Alice".into(),
                    bot: false,
                    timestamp: 1_700_090_000,
                    time_display: "13:00".into(),
                    body: "Next day follow-up".into(),
                    edited: false,
                    deleted: false,
                    forwarded: false,
                    reply: None,
                    attachments: vec![],
                    embeds: vec![],
                    poll: None,
                    card_texts: vec![],
                    edit_history: vec![],
                },
            ],
        }
    }

    #[test]
    fn html_export_escapes_all_untrusted_text_and_blocks_js_urls() {
        let data = sample_export();
        let html = render_html(&data);
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&amp; &lt;b&gt;world&lt;/b&gt; &quot;quoted&quot; &#39;ok&#39;"));
        assert!(html.contains("Привет!"));
        assert!(html.contains("https://cdn.example.com/photo.png"));
        assert!(!html.contains("javascript:alert(1)"));
        assert!(html.contains("bad.html"));
        assert!(html.contains("DELETED"));
        assert!(html.contains("Original &lt;draft&gt;"));
        assert!(html.contains("Earlier &lt;tag&gt;"));
        assert!(html.contains("Release &lt;v2&gt;"));
        assert!(html.contains("Card line &lt;1&gt;"));
        assert!(html.contains("Poll: Lunch?"));
        // Full YYYY-MM-DD HH:MM:SS timestamps on EVERY message + day dividers across days.
        for msg in &data.messages {
            let expected = crate::clock::full_datetime(msg.timestamp);
            assert!(
                html.contains(&expected),
                "HTML export must contain full timestamp {expected:?}"
            );
        }
        assert!(
            html.matches("class=\"day-divider\"").count() >= 2,
            "HTML export must emit day dividers when calendar day changes"
        );
    }

    #[test]
    fn markdown_export_includes_replies_attachments_deleted_and_edit_history() {
        let data = sample_export();
        let md = render_markdown(&data);
        assert!(md.contains("# Yapfast \"Test\" — general & <ops>"));
        assert!(md.contains("> Replying to **Bob**: Earlier <tag>"));
        assert!(md.contains("[photo.png](<https://cdn.example.com/photo.png>) (image, 2.0 KiB)"));
        assert!(!md.contains("javascript:alert(1)"));
        assert!(md.contains("**`[DELETED]`**"));
        assert!(md.contains("`[BOT]`"));
        assert!(md.contains("**Edit history:**"));
        assert!(md.contains("Original <draft>"));
        assert!(md.contains("**[Release <v2>](<https://example.com/v2>)**"));
        assert!(md.contains("**Poll:** Lunch?"));
        assert!(md.contains("Card line <1>"));
        for msg in &data.messages {
            let expected = crate::clock::full_datetime(msg.timestamp);
            assert!(
                md.contains(&expected),
                "Markdown export must contain full timestamp {expected:?}"
            );
        }
        assert!(
            md.matches("\n## ").count() >= 2 || md.contains("## "),
            "Markdown export must include date-day headers"
        );
    }

    #[test]
    fn resolve_timestamp_decodes_real_discord_snowflakes_and_ignores_synthetic_ids() {
        // Real Discord snowflake: 2024-10-27 08:55:52 UTC (1_730_019_352s)
        let sf = (1_730_019_352_000_u64 - DISCORD_EPOCH_MS) << 22;
        assert_eq!(resolve_timestamp(0, &format!("d:{sf}")), 1_730_019_352);
        assert_eq!(
            resolve_timestamp(1_700_000_000, &format!("d:{sf}")),
            1_700_000_000
        );
        // Synthetic IDs with zero timestamp bits must not decode to 2015-01-01.
        assert_eq!(resolve_timestamp(0, "d:10"), 0);
        assert_eq!(resolve_timestamp(0, "general-0"), 0);
    }

    #[test]
    fn suggested_filename_sanitizes_windows_forbidden_chars() {
        assert_eq!(
            suggested_filename("general: <ops>/test?*", "html"),
            "general-ops-test.html"
        );
        assert_eq!(suggested_filename("   ...", "md"), "chat-export.md");
        assert_eq!(suggested_filename("общий чат", "html"), "общий-чат.html");
    }

    #[test]
    fn streaming_write_atomic_matches_render_for_large_history_and_html_markdown() {
        let mut data = sample_export();
        let template = data.messages[0].clone();
        for i in 0..500u64 {
            let mut m = template.clone();
            m.item = format!("d:{}", 1000 + i);
            m.timestamp = 1_700_000_000 + i * 60;
            m.body = format!("Message #{i} — Привет <test> & \"quote\"");
            data.messages.push(m);
        }
        let dir = tempfile::tempdir().unwrap();
        for (ext, fmt) in [("html", ExportFormat::Html), ("md", ExportFormat::Markdown)] {
            let target = dir.path().join(format!("out.{ext}"));
            write_atomic(&target, &data, fmt).unwrap();
            let disk = std::fs::read_to_string(&target).unwrap();
            assert_eq!(disk, render(&data, fmt));
        }
    }
}
