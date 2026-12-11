//! Built-in 1-click message translation state, language catalog, and bounded LRU cache.
//!
//! All network I/O stays in the service layer (`yapfast_discord::translate`); this
//! module owns pure state, language selection, and deterministic memory bounds.

use std::collections::{HashMap, VecDeque};

/// Hard ceiling on cached translation entries.
pub const MAX_CACHE_ENTRIES: usize = 256;

/// Hard ceiling on total memory retained by the translation cache (512 KiB).
pub const MAX_CACHE_BYTES: usize = 512 * 1024;

/// Maximum number of per-message translation states retained in `AppState`.
pub const MAX_TRACKED_MESSAGES: usize = 200;

/// Maximum concurrent translation requests allowed in flight at once.
pub const MAX_IN_FLIGHT: usize = 4;

/// Maximum recent messages auto-translated in one burst when toggling channel auto-translate.
pub const MAX_AUTO_TRANSLATE_BURST: usize = 12;

/// Maximum characters accepted from a single message body for translation.
pub const MAX_TRANSLATE_CHARS: usize = 4000;

/// A selectable translation target language in Settings -> Messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetLanguage {
    pub code: &'static str,
    pub en: &'static str,
    pub ru: &'static str,
}

/// Curated target language choices; `"auto"` tracks the active UI language.
pub const TARGET_LANGUAGES: &[TargetLanguage] = &[
    TargetLanguage {
        code: "auto",
        en: "Auto (UI language)",
        ru: "Авто (язык интерфейса)",
    },
    TargetLanguage {
        code: "en",
        en: "English",
        ru: "Английский (English)",
    },
    TargetLanguage {
        code: "ru",
        en: "Russian (Русский)",
        ru: "Русский",
    },
    TargetLanguage {
        code: "uk",
        en: "Ukrainian (Українська)",
        ru: "Украинский (Українська)",
    },
    TargetLanguage {
        code: "de",
        en: "German (Deutsch)",
        ru: "Немецкий (Deutsch)",
    },
    TargetLanguage {
        code: "fr",
        en: "French (Français)",
        ru: "Французский (Français)",
    },
    TargetLanguage {
        code: "es",
        en: "Spanish (Español)",
        ru: "Испанский (Español)",
    },
    TargetLanguage {
        code: "pl",
        en: "Polish (Polski)",
        ru: "Польский (Polski)",
    },
    TargetLanguage {
        code: "ja",
        en: "Japanese (日本語)",
        ru: "Японский (日本語)",
    },
    TargetLanguage {
        code: "zh-CN",
        en: "Chinese (中文)",
        ru: "Китайский (中文)",
    },
];

/// Normalizes a persisted or user-supplied language code to one in [`TARGET_LANGUAGES`].
pub fn normalize_target_code(code: &str) -> &'static str {
    let trimmed = code.trim();
    TARGET_LANGUAGES
        .iter()
        .find(|lang| lang.code.eq_ignore_ascii_case(trimmed))
        .map_or("auto", |lang| lang.code)
}

/// Returns the dropdown index of a language code (defaulting to 0 = `"auto"`).
pub fn target_language_index(code: &str) -> usize {
    let normalized = normalize_target_code(code);
    TARGET_LANGUAGES
        .iter()
        .position(|lang| lang.code == normalized)
        .unwrap_or(0)
}

/// Returns the language code at `index` in [`TARGET_LANGUAGES`], falling back to `"auto"`.
pub fn target_language_code(index: usize) -> &'static str {
    TARGET_LANGUAGES.get(index).map_or("auto", |lang| lang.code)
}

/// Resolves `"auto"` against the active UI language (`"ru"` or `"en"`).
pub fn effective_target_lang(configured: &str, ui_ru: bool) -> &'static str {
    let code = normalize_target_code(configured);
    if code == "auto" {
        if ui_ru { "ru" } else { "en" }
    } else {
        code
    }
}

/// Formats a compact source -> target language label like `"EN → RU"` or `"RU"`.
pub fn format_lang_pair(source: Option<&str>, target: &str) -> String {
    let target_upper = target.trim().to_ascii_uppercase();
    match source.map(str::trim).filter(|s| !s.is_empty()) {
        Some(src) => format!("{} → {target_upper}", src.to_ascii_uppercase()),
        None => target_upper,
    }
}

/// UTF-8 safe truncation to at most `MAX_TRANSLATE_CHARS` Unicode scalar values.
pub fn truncate_text(text: &str) -> &str {
    match text.char_indices().nth(MAX_TRANSLATE_CHARS) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

/// Current translation lifecycle state for a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslationStatus {
    Loading,
    Ready {
        text: String,
        source_lang: Option<String>,
        target_lang: String,
    },
    Error(String),
}

/// Per-message translation state rendered beneath the message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageTranslation {
    pub room: String,
    pub status: TranslationStatus,
    pub visible: bool,
    pub source_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedTranslation {
    pub text: String,
    pub source_lang: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    target_lang: String,
    text: String,
}

impl CacheKey {
    fn bytes(&self) -> usize {
        self.target_lang.capacity() + self.text.capacity()
    }
}

impl CachedTranslation {
    fn bytes(&self) -> usize {
        self.text.capacity() + self.source_lang.as_ref().map_or(0, String::capacity)
    }
}

/// Deterministic bounded in-memory LRU cache for message translations.
#[derive(Clone, Debug)]
pub struct TranslateCache {
    entries: HashMap<CacheKey, CachedTranslation>,
    /// Oldest-used key at front, most-recently-used at back.
    order: VecDeque<CacheKey>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for TranslateCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TranslateCache {
    pub fn new() -> Self {
        Self::with_limits(MAX_CACHE_ENTRIES, MAX_CACHE_BYTES)
    }

    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1024),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    pub fn get(&mut self, target_lang: &str, text: &str) -> Option<CachedTranslation> {
        let key = CacheKey {
            target_lang: target_lang.to_owned(),
            text: text.to_owned(),
        };
        let value = self.entries.get(&key)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        Some(value)
    }

    pub fn insert(
        &mut self,
        target_lang: String,
        source_text: String,
        translated: String,
        source_lang: Option<String>,
    ) {
        let key = CacheKey {
            target_lang,
            text: source_text,
        };
        let value = CachedTranslation {
            text: translated,
            source_lang,
        };
        let entry_bytes = key.bytes() + value.bytes();
        // Refuse to cache a single entry larger than the entire byte ceiling.
        if entry_bytes > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(key.bytes() + old.bytes());
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.enforce_limits();
    }

    fn enforce_limits(&mut self) {
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(oldest.bytes() + removed.bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_normalization_and_auto_resolution() {
        assert_eq!(normalize_target_code("RU"), "ru");
        assert_eq!(normalize_target_code("zh-cn"), "zh-CN");
        assert_eq!(normalize_target_code("unknown"), "auto");
        assert_eq!(effective_target_lang("auto", true), "ru");
        assert_eq!(effective_target_lang("auto", false), "en");
        assert_eq!(effective_target_lang("de", true), "de");
        assert_eq!(format_lang_pair(Some("en"), "ru"), "EN → RU");
        assert_eq!(format_lang_pair(None, "ru"), "RU");
    }

    #[test]
    fn cache_evicts_lru_by_entry_count() {
        let mut cache = TranslateCache::with_limits(2, 64 * 1024);
        cache.insert("ru".into(), "one".into(), "один".into(), Some("en".into()));
        cache.insert("ru".into(), "two".into(), "два".into(), Some("en".into()));
        // Touch "one" so "two" becomes the oldest entry.
        assert_eq!(
            cache.get("ru", "one").map(|c| c.text),
            Some("один".to_owned())
        );
        cache.insert("ru".into(), "three".into(), "три".into(), Some("en".into()));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("ru", "two").is_none());
        assert!(cache.get("ru", "one").is_some());
        assert!(cache.get("ru", "three").is_some());
    }

    #[test]
    fn cache_evicts_by_byte_ceiling() {
        let mut cache = TranslateCache::with_limits(100, 1024);
        let big_src = "a".repeat(300);
        let big_dst = "б".repeat(150);
        cache.insert("ru".into(), big_src.clone(), big_dst.clone(), None);
        cache.insert("ru".into(), format!("{big_src}2"), big_dst.clone(), None);
        assert!(cache.total_bytes() <= 1024);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn truncate_text_respects_utf8_boundaries() {
        let cyrillic = "Привет🌍".repeat(600);
        let truncated = truncate_text(&cyrillic);
        assert_eq!(truncated.chars().count(), MAX_TRANSLATE_CHARS);
    }
}
