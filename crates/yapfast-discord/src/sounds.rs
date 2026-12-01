//! On-demand discovery and download of Discord's official notification and call
//! `.mp3` assets from the web client bundle (`https://discord.com/app`), using
//! [`crate::api::Api`]'s HTTP client so configured proxies apply automatically.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::header;

const WEB_ORIGIN: &str = "https://discord.com";
const WEB_APP: &str = "https://discord.com/app";
const MAX_HTML_BYTES: usize = 2 << 20;
const MAX_BUNDLE_BYTES: usize = 24 << 20;
const MAX_SOUND_BYTES: usize = 1 << 20;
const MAX_FALLBACK_SCRIPTS: usize = 6;

/// One Yapfast sound slot mapped to Discord's webpack asset filename.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscordSoundSlot {
    pub key: &'static str,
    pub webpack_name: &'static str,
    pub ring: bool,
}

/// All 14 sound slots supported by Yapfast's Discord sound pack.
pub const DISCORD_SOUND_SLOTS: [DiscordSoundSlot; 14] = [
    DiscordSoundSlot {
        key: "join",
        webpack_name: "./user_join.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "leave",
        webpack_name: "./user_leave.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "mute",
        webpack_name: "./mute.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "unmute",
        webpack_name: "./unmute.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "deafen",
        webpack_name: "./deafen.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "undeafen",
        webpack_name: "./undeafen.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "message",
        webpack_name: "./message1.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "mention",
        webpack_name: "./message1.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "viewer_join",
        webpack_name: "./stream_user_joined.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "viewer_leave",
        webpack_name: "./stream_user_left.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "stream_start",
        webpack_name: "./stream_started.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "stream_stop",
        webpack_name: "./stream_ended.mp3",
        ring: false,
    },
    DiscordSoundSlot {
        key: "ring",
        webpack_name: "./call_ringing.mp3",
        ring: true,
    },
    DiscordSoundSlot {
        key: "ringback",
        webpack_name: "./call_calling.mp3",
        ring: true,
    },
];

/// Extracts `/assets/*.js` script paths from Discord's web app HTML, putting
/// `web.<hash>.js` first and keeping a bounded fallback list of named chunks.
pub(crate) fn parse_script_paths(html: &str) -> Vec<String> {
    let mut web_bundles = Vec::new();
    let mut fallbacks = Vec::new();
    let mut seen = HashSet::new();
    let bytes = html.as_bytes();
    let mut pos = 0;
    while let Some(rel) = find_ascii_case_insensitive(&bytes[pos..], b"<script") {
        let tag_start = pos + rel;
        let Some(tag_end_rel) = bytes[tag_start..].iter().position(|&b| b == b'>') else {
            break;
        };
        let tag = &html[tag_start..tag_start + tag_end_rel + 1];
        pos = tag_start + tag_end_rel + 1;
        let Some(src) = extract_attr(tag, "src") else {
            continue;
        };
        if !src.starts_with("/assets/") || !src.ends_with(".js") {
            continue;
        }
        if !seen.insert(src.to_owned()) {
            continue;
        }
        let filename = &src["/assets/".len()..];
        if filename.starts_with("web.") {
            web_bundles.push(src.to_owned());
        } else if !filename.starts_with("sentry.")
            && !filename.starts_with("libdiscore-")
            && !filename.starts_with("vnd-")
            && !filename.starts_with("fast-connect.")
            && filename
                .split('.')
                .next()
                .is_some_and(|stem| stem.bytes().any(|b| !b.is_ascii_digit()))
            && fallbacks.len() < MAX_FALLBACK_SCRIPTS
        {
            fallbacks.push(src.to_owned());
        }
    }
    web_bundles.extend(fallbacks);
    web_bundles
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn extract_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let pattern = format!("{name}=");
    let pat = pattern.as_bytes();
    let mut pos = 0;
    while let Some(rel) = find_ascii_case_insensitive(&bytes[pos..], pat) {
        let start = pos + rel;
        let valid_boundary =
            start == 0 || bytes[start - 1].is_ascii_whitespace() || bytes[start - 1] == b'<';
        let value_start = start + pat.len();
        pos = value_start;
        if !valid_boundary || value_start >= bytes.len() {
            continue;
        }
        let quote = bytes[value_start];
        if quote == b'"' || quote == b'\'' {
            let rest = &tag[value_start + 1..];
            if let Some(end) = rest.find(quote as char) {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

/// Parses Discord's webpack sound context map (`{"./user_join.mp3":"191972",...}`)
/// and matching module asset exports (`191972(e,t,n){...e.exports=n.p+"<hash>.mp3"}`)
/// in a single scan over `.mp3"` occurrences.
pub(crate) fn parse_sound_urls(js: &str, wanted: &[&str]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if wanted.is_empty() {
        return out;
    }
    let Some(anchor) = js
        .find("\"./user_join.mp3\"")
        .or_else(|| js.find("\"./message1.mp3\""))
        .or_else(|| js.find("\"./stream_started.mp3\""))
    else {
        return out;
    };
    let map_search_start = anchor.saturating_sub(16_384);
    let Some(open_brace) = js[map_search_start..anchor].rfind('{') else {
        return out;
    };
    let map_start = map_search_start + open_brace;
    let map_search_end = (anchor + 16_384).min(js.len());
    let Some(close_brace) = js[anchor..map_search_end].find('}') else {
        return out;
    };
    let map_slice = &js[map_start..anchor + close_brace + 1];

    // Map module_id -> list of requested webpack filenames pointing to it.
    let mut needed_ids: HashMap<String, Vec<String>> = HashMap::new();
    for &name in wanted {
        if let Some(id) = lookup_map_module_id(map_slice, name) {
            let entry = needed_ids.entry(id).or_default();
            if !entry.iter().any(|existing| existing == name) {
                entry.push(name.to_owned());
            }
        }
    }
    if needed_ids.is_empty() {
        return out;
    }

    let bytes = js.as_bytes();
    for (mp3_pos, _) in js.match_indices(".mp3\"") {
        // Walk back to the opening quote of the asset path (bounded to 128 bytes).
        let quote_search_start = mp3_pos.saturating_sub(128);
        let Some(open_quote_rel) = bytes[quote_search_start..mp3_pos]
            .iter()
            .rposition(|&b| b == b'"')
        else {
            continue;
        };
        let open_quote = quote_search_start + open_quote_rel;
        let asset = &js[open_quote + 1..mp3_pos + 4];
        // Context map keys start with "./"; module exports are hashed filenames or "/assets/...".
        if asset.starts_with("./") || asset.is_empty() {
            continue;
        }
        let body_search_start = open_quote.saturating_sub(160);
        let Some(brace_rel) = bytes[body_search_start..open_quote]
            .iter()
            .rposition(|&b| b == b'{')
        else {
            continue;
        };
        let brace_pos = body_search_start + brace_rel;
        let Some(module_id) = extract_module_id_before_brace(js, brace_pos) else {
            continue;
        };
        let Some(names) = needed_ids.get(module_id) else {
            continue;
        };
        let Some(url) = normalize_asset_url(asset) else {
            continue;
        };
        for name in names {
            out.entry(name.clone()).or_insert_with(|| url.clone());
        }
        if out.len() >= wanted.len() {
            break;
        }
    }
    out
}

fn lookup_map_module_id(map_slice: &str, name: &str) -> Option<String> {
    let key = format!("\"{name}\"");
    let pos = map_slice.find(&key)?;
    let rest = map_slice[pos + key.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let id = &quoted[..end];
        (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .then(|| id.to_owned())
    } else {
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        (len > 0).then(|| rest[..len].to_owned())
    }
}

fn extract_module_id_before_brace(js: &str, brace_pos: usize) -> Option<&str> {
    let head = js[brace_pos.saturating_sub(64)..brace_pos].trim_end();
    // Skip optional arrow `=>`.
    let head = head.strip_suffix("=>").map_or(head, str::trim_end);
    // Must end with parameter list `(...)`.
    let before_close = head.strip_suffix(')')?;
    let open_paren = before_close.rfind('(')?;
    let mut prefix = before_close[..open_paren].trim_end();
    // Handle `191972:function(e,t,n)` and `191972:(e,t,n)=>`.
    if let Some(before_fn) = prefix.strip_suffix("function") {
        prefix = before_fn.trim_end();
    }
    if let Some(before_colon) = prefix.strip_suffix(':') {
        prefix = before_colon.trim_end();
    }
    // Optional quoted key `"191972"`.
    if let Some(inner) = prefix.strip_suffix('"') {
        let open_quote = inner.rfind('"')?;
        let id = &inner[open_quote + 1..];
        let boundary = inner[..open_quote].trim_end();
        let ok_boundary =
            boundary.is_empty() || matches!(boundary.as_bytes().last(), Some(b',' | b'{' | b';'));
        return (ok_boundary
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then_some(id);
    }
    let id_start = prefix
        .bytes()
        .rposition(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        .map_or(0, |idx| idx + 1);
    let id = &prefix[id_start..];
    let boundary = prefix[..id_start].trim_end();
    let ok_boundary =
        boundary.is_empty() || matches!(boundary.as_bytes().last(), Some(b',' | b'{' | b';'));
    (ok_boundary && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

fn normalize_asset_url(asset: &str) -> Option<String> {
    if !asset.ends_with(".mp3") {
        return None;
    }
    if let Some(path) = asset.strip_prefix("/assets/") {
        if path.is_empty()
            || path.contains("..")
            || !path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        {
            return None;
        }
        return Some(format!("{WEB_ORIGIN}/assets/{path}"));
    }
    if asset.starts_with("https://discord.com/assets/")
        || asset.starts_with("https://cdn.discordapp.com/")
    {
        return Some(asset.to_owned());
    }
    if asset
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Some(format!("{WEB_ORIGIN}/assets/{asset}"));
    }
    None
}

async fn read_capped(
    mut response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if out.len().saturating_add(chunk.len()) > limit {
            bail!("{label} exceeds {limit} bytes");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Fetches the requested webpack sound filenames (e.g. `"./user_join.mp3"`) from
/// Discord's live web bundle, returning a map of `webpack_name -> raw .mp3 bytes`.
pub async fn fetch_missing_mp3s(missing_files: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
    if crate::client::test_server().is_some() || missing_files.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<&str> = Vec::new();
    for &file in missing_files {
        if !unique.contains(&file) {
            unique.push(file);
        }
    }
    let api = crate::api::Api::anonymous()?;
    let http = api.http();

    let html_bytes = tokio::time::timeout(Duration::from_secs(15), async {
        let response = http
            .get(WEB_APP)
            .header(header::ACCEPT, "text/html")
            .send()
            .await?
            .error_for_status()?;
        read_capped(response, MAX_HTML_BYTES, "Discord web app HTML").await
    })
    .await
    .context("timed out loading Discord web app page")??;
    let html = String::from_utf8_lossy(&html_bytes);
    let scripts = parse_script_paths(&html);
    if scripts.is_empty() {
        bail!("no asset scripts found on Discord web page");
    }

    let mut urls = HashMap::new();
    for path in scripts {
        let script_url = format!("{WEB_ORIGIN}{path}");
        let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(25), async {
            let response = http.get(&script_url).send().await?.error_for_status()?;
            read_capped(response, MAX_BUNDLE_BYTES, "Discord web script").await
        })
        .await
        else {
            continue;
        };
        let js = String::from_utf8_lossy(&bytes);
        urls = parse_sound_urls(&js, &unique);
        if !urls.is_empty() {
            break;
        }
    }
    for &name in &unique {
        if !urls.contains_key(name) {
            tracing::warn!(
                sound = name,
                "Discord web bundle did not expose sound asset"
            );
        }
    }
    if urls.is_empty() {
        return Ok(HashMap::new());
    }

    let downloads: Vec<(String, String)> = urls.into_iter().collect();
    let results: Vec<(String, Option<Vec<u8>>)> = futures_util::stream::iter(downloads)
        .map(|(name, url)| async move {
            let fetched = tokio::time::timeout(Duration::from_secs(15), async {
                let response = http.get(&url).send().await?.error_for_status()?;
                read_capped(response, MAX_SOUND_BYTES, "Discord sound asset").await
            })
            .await;
            match fetched {
                Ok(Ok(bytes)) if !bytes.is_empty() => (name, Some(bytes)),
                Ok(Err(error)) => {
                    tracing::warn!(sound = %name, %error, "failed to download Discord sound");
                    (name, None)
                }
                Err(_) => {
                    tracing::warn!(sound = %name, "timed out downloading Discord sound");
                    (name, None)
                }
                _ => (name, None),
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;

    let mut out = HashMap::new();
    for (name, bytes) in results {
        if let Some(bytes) = bytes {
            out.insert(name, bytes);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_script_paths_prioritizing_web_bundle() {
        let html = r#"
            <html><head>
            <script defer src="/assets/12345.abcdef.js"></script>
            <script defer src="/assets/sentry.e6ee8cfb.js"></script>
            <script defer src="/assets/vnd-emoji.37018cbf.js"></script>
            <script defer src="/assets/app.11223344.js"></script>
            <script defer src="/assets/web.a68d734c7e97e002.js"></script>
            </head></html>
        "#;
        let scripts = parse_script_paths(html);
        assert_eq!(
            scripts,
            vec!["/assets/web.a68d734c7e97e002.js", "/assets/app.11223344.js",]
        );
    }

    #[test]
    fn parses_real_discord_webpack_sound_map_and_module_exports() {
        let bundle = r#"
            ,696354(e,t,n){var i={"./call_calling.mp3":"230937","./call_ringing.mp3":"561771","./deafen.mp3":"769869","./message1.mp3":"31742","./mute.mp3":645951,"./stream_ended.mp3":"922885","./stream_started.mp3":"860586","./stream_user_joined.mp3":"998282","./stream_user_left.mp3":"272130","./undeafen.mp3":"968240","./unmute.mp3":"112694","./user_join.mp3":"191972","./user_leave.mp3":"99997"};function r(e){return n(i[e])}}
            ,191972(e,t,n){"use strict";e.exports=n.p+"b135ff6c8e091b43.mp3"}
            ,99997(e,t,n){"use strict";e.exports=n.p+"7b9a183742515fc2.mp3"}
            ,645951:function(e,t,n){e.exports=n.p+"mutehash12345678.mp3"}
            ,112694(e,t,n){"use strict";e.exports="/assets/e74c4a06134a20e4.mp3"}
            ,"769869":(e,t,n)=>{e.exports=n.p+"deafenhash123456.mp3"}
            ,968240(e,t,n){"use strict";e.exports=n.p+"b150f03c89944403.mp3"}
            ,31742(e,t,n){"use strict";e.exports=n.p+"msg1hash12345678.mp3"}
            ,860586(e,t,n){"use strict";e.exports=n.p+"abe52a3c92953edb.mp3"}
            ,922885(e,t,n){"use strict";e.exports=n.p+"endedhash1234567.mp3"}
            ,998282(e,t,n){"use strict";e.exports=n.p+"viewjoin12345678.mp3"}
            ,272130(e,t,n){"use strict";e.exports=n.p+"viewleft12345678.mp3"}
            ,561771(e,t,n){"use strict";e.exports=n.p+"c2a7111bb44b8da0.mp3"}
            ,230937(e,t,n){"use strict";e.exports=n.p+"5146737af413d88e.mp3"}
        "#;
        let wanted: Vec<&str> = DISCORD_SOUND_SLOTS
            .iter()
            .map(|slot| slot.webpack_name)
            .collect();
        let urls = parse_sound_urls(bundle, &wanted);
        assert_eq!(
            urls.get("./user_join.mp3").map(String::as_str),
            Some("https://discord.com/assets/b135ff6c8e091b43.mp3")
        );
        assert_eq!(
            urls.get("./mute.mp3").map(String::as_str),
            Some("https://discord.com/assets/mutehash12345678.mp3")
        );
        assert_eq!(
            urls.get("./unmute.mp3").map(String::as_str),
            Some("https://discord.com/assets/e74c4a06134a20e4.mp3")
        );
        assert_eq!(
            urls.get("./deafen.mp3").map(String::as_str),
            Some("https://discord.com/assets/deafenhash123456.mp3")
        );
        assert_eq!(
            urls.get("./call_ringing.mp3").map(String::as_str),
            Some("https://discord.com/assets/c2a7111bb44b8da0.mp3")
        );
        assert_eq!(
            urls.get("./call_calling.mp3").map(String::as_str),
            Some("https://discord.com/assets/5146737af413d88e.mp3")
        );
        // 13 unique webpack files across the 14 slots (message + mention share message1.mp3).
        assert_eq!(urls.len(), 13);
    }
}
