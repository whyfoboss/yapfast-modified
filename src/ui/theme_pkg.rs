//! Versioned, validated JSON theme packages, curated bundled marketplace themes,
//! style overrides, and WCAG contrast verification.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use slint::Color;

use super::{i18n::tr, theme};

/// Current JSON theme package format version.
pub const THEME_SCHEMA_VERSION: u32 = 1;
/// Maximum accepted JSON size when importing or parsing a theme package.
pub const MAX_THEME_PACKAGE_BYTES: usize = 256 * 1024;

/// Bounded layout/geometry overrides that a custom or marketplace theme may
/// layer cleanly on top of one of Yapfast's built-in UI styles.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StyleOverrides {
    pub panel_radius: Option<f32>,
    pub card_radius: Option<f32>,
    pub button_radius: Option<f32>,
    pub input_radius: Option<f32>,
    pub panel_gap: Option<f32>,
    pub border_width: Option<f32>,
    pub avatar_radius_ratio: Option<f32>,
    pub compact_density: Option<bool>,
    pub show_dividers: Option<bool>,
    pub font_family: Option<String>,
}

impl StyleOverrides {
    /// Clamps numeric values into safe UI ranges and strips control characters
    /// from any requested font family name.
    pub fn sanitized(&self) -> Self {
        let clamp = |value: Option<f32>, min: f32, max: f32| {
            value.filter(|v| v.is_finite()).map(|v| v.clamp(min, max))
        };
        let font_family = self
            .font_family
            .as_deref()
            .map(clean_text)
            .filter(|s| !s.is_empty())
            .map(|mut s| {
                if s.chars().count() > 80 {
                    s = s.chars().take(80).collect();
                }
                s
            });
        Self {
            panel_radius: clamp(self.panel_radius, 0.0, 24.0),
            card_radius: clamp(self.card_radius, 0.0, 24.0),
            button_radius: clamp(self.button_radius, 0.0, 20.0),
            input_radius: clamp(self.input_radius, 0.0, 20.0),
            panel_gap: clamp(self.panel_gap, 0.0, 16.0),
            border_width: clamp(self.border_width, 0.0, 3.0),
            avatar_radius_ratio: clamp(self.avatar_radius_ratio, 0.0, 0.5),
            compact_density: self.compact_density,
            show_dividers: self.show_dividers,
            font_family,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.panel_radius.is_none()
            && self.card_radius.is_none()
            && self.button_radius.is_none()
            && self.input_radius.is_none()
            && self.panel_gap.is_none()
            && self.border_width.is_none()
            && self.avatar_radius_ratio.is_none()
            && self.compact_density.is_none()
            && self.show_dividers.is_none()
            && self.font_family.as_deref().is_none_or(str::is_empty)
    }

    /// Applies scalar overrides onto `style` (font overrides are applied separately
    /// because [`theme::Style::font_family`] is `'static`).
    pub fn apply_to(&self, style: &mut theme::Style) {
        let clean = self.sanitized();
        if let Some(v) = clean.panel_radius {
            style.panel_radius = v;
        }
        if let Some(v) = clean.card_radius {
            style.card_radius = v;
        }
        if let Some(v) = clean.button_radius {
            style.button_radius = v;
        }
        if let Some(v) = clean.input_radius {
            style.input_radius = v;
        }
        if let Some(v) = clean.panel_gap {
            style.panel_gap = v;
        }
        if let Some(v) = clean.border_width {
            style.border_width = v;
        }
        if let Some(v) = clean.avatar_radius_ratio {
            style.avatar_radius_ratio = v;
        }
        if let Some(v) = clean.compact_density {
            style.compact_density = v;
        }
        if let Some(v) = clean.show_dividers {
            style.show_dividers = v;
        }
    }
}

/// Shareable JSON theme package (`schema_version = 1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemePackage {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub author: String,
    pub description: String,
    pub description_ru: String,
    pub base_ui_theme: String,
    pub base_palette: String,
    pub dark: Option<bool>,
    pub colours: BTreeMap<String, String>,
    pub style_overrides: StyleOverrides,
    pub tags: Vec<String>,
    pub license: String,
}

impl Default for ThemePackage {
    fn default() -> Self {
        Self {
            schema_version: THEME_SCHEMA_VERSION,
            id: String::new(),
            name: String::new(),
            author: String::new(),
            description: String::new(),
            description_ru: String::new(),
            base_ui_theme: theme::UI_THEMES[0].id.to_owned(),
            base_palette: theme::BUILT_IN[0].id.to_owned(),
            dark: None,
            colours: BTreeMap::new(),
            style_overrides: StyleOverrides::default(),
            tags: Vec::new(),
            license: "MIT".to_owned(),
        }
    }
}

impl ThemePackage {
    /// Localized description matching current UI language.
    pub fn localized_description(&self) -> &str {
        if super::i18n::is_ru() && !self.description_ru.trim().is_empty() {
            &self.description_ru
        } else {
            &self.description
        }
    }
}

/// Validated package paired with an optional non-fatal WCAG contrast warning.
#[derive(Clone, Debug)]
pub struct ValidatedTheme {
    pub package: ThemePackage,
    pub contrast_warning: Option<String>,
}

fn clean_text(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control() || *ch == ' ')
        .collect::<String>()
        .trim()
        .to_owned()
}

fn clamp_chars(raw: &str, max: usize) -> String {
    let cleaned = clean_text(raw);
    if cleaned.chars().count() <= max {
        cleaned
    } else {
        cleaned.chars().take(max).collect()
    }
}

fn token_name(name: &str) -> String {
    name.replace('_', "-")
}

fn token_index(token: &str) -> Option<usize> {
    theme::Theme::NAMES.iter().position(|name| {
        name.bytes()
            .map(|b| if b == b'_' { b'-' } else { b })
            .eq(token.bytes())
    })
}

/// WCAG 2.1 relative luminance for an opaque/composited sRGB colour.
pub fn relative_luminance(colour: Color) -> f64 {
    let channel = |c: u8| -> f64 {
        let srgb = f64::from(c) / 255.0;
        if srgb <= 0.03928 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(colour.red())
        + 0.7152 * channel(colour.green())
        + 0.0722 * channel(colour.blue())
}

/// WCAG contrast ratio between two colours (`1.0..=21.0`).
pub fn contrast_ratio(fg: Color, bg: Color) -> f64 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (bright, dark) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (bright + 0.05) / (dark + 0.05)
}

/// Evaluates key foreground/background contrast pairs of a palette for the Theme Editor
/// contrast indicator (non-blocking warnings, localized RU/EN).
pub fn contrast_summary(palette: &theme::Theme, ru: bool) -> (String, bool) {
    let checks: [(&str, &str, Color, Color, f64); 6] = [
        ("Text", "Текст", palette.text, palette.chat, 4.5),
        ("Muted", "Приглуш.", palette.muted, palette.chat, 3.0),
        ("Active", "Выбор", palette.text, palette.active, 3.0),
        ("Accent", "Акцент", palette.on_accent, palette.accent, 4.5),
        ("Danger", "Опасн.", palette.on_danger, palette.danger, 4.5),
        ("Raised", "Кнопки", palette.text, palette.raised, 4.5),
    ];
    let mut worst = f64::INFINITY;
    let mut warnings = Vec::new();
    for (en, ru_name, fg, bg, min_ratio) in checks {
        let ratio = contrast_ratio(fg, bg);
        if ratio < worst {
            worst = ratio;
        }
        if ratio < min_ratio {
            let label = if ru { ru_name } else { en };
            warnings.push(format!("{label} {ratio:.1}:1"));
        }
    }
    if warnings.is_empty() {
        let text_ratio = contrast_ratio(palette.text, palette.chat);
        let msg = if ru {
            format!("Контраст в норме (текст {text_ratio:.1}:1, мин. {worst:.1}:1)")
        } else {
            format!("Contrast OK (text {text_ratio:.1}:1, min {worst:.1}:1)")
        };
        (msg, false)
    } else {
        let joined = warnings.join(" · ");
        let msg = if ru {
            format!("Низкий контраст: {joined}")
        } else {
            format!("Low contrast: {joined}")
        };
        (msg, true)
    }
}

/// Serializes a saved [`theme::Custom`] theme into a portable v1 JSON string.
pub fn export_custom(custom: &theme::Custom) -> String {
    let colours = theme::Theme::NAMES
        .iter()
        .enumerate()
        .filter_map(|(idx, name)| Some((token_name(name), theme::hex(custom.theme.colour(idx)?))))
        .collect();
    let pkg = ThemePackage {
        schema_version: THEME_SCHEMA_VERSION,
        id: custom.id.clone(),
        name: custom.name.clone(),
        author: custom.author.clone(),
        description: custom.description.clone(),
        description_ru: String::new(),
        base_ui_theme: custom
            .base_ui_theme
            .clone()
            .unwrap_or_else(|| theme::UI_THEMES[0].id.to_owned()),
        base_palette: custom.base.to_owned(),
        dark: Some(custom.theme.dark),
        colours,
        style_overrides: custom.style_overrides.sanitized(),
        tags: Vec::new(),
        license: "Custom".to_owned(),
    };
    serde_json::to_string_pretty(&pkg).unwrap_or_default()
}

/// Input bundle for serializing an active or in-progress theme package.
pub struct ExportInput<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub author: &'a str,
    pub description: &'a str,
    pub base_ui_theme: &'a str,
    pub base_palette: &'a str,
    pub palette: &'a theme::Theme,
    pub style_overrides: StyleOverrides,
}

/// Serializes any active theme state into a portable v1 JSON string.
pub fn export_active(input: ExportInput<'_>) -> String {
    let colours = theme::Theme::NAMES
        .iter()
        .enumerate()
        .filter_map(|(idx, tok)| Some((token_name(tok), theme::hex(input.palette.colour(idx)?))))
        .collect();
    let pkg = ThemePackage {
        schema_version: THEME_SCHEMA_VERSION,
        id: input.id.to_owned(),
        name: input.name.to_owned(),
        author: input.author.to_owned(),
        description: input.description.to_owned(),
        description_ru: String::new(),
        base_ui_theme: input.base_ui_theme.to_owned(),
        base_palette: input.base_palette.to_owned(),
        dark: Some(input.palette.dark),
        colours,
        style_overrides: input.style_overrides.sanitized(),
        tags: Vec::new(),
        license: "Custom".to_owned(),
    };
    serde_json::to_string_pretty(&pkg).unwrap_or_default()
}

/// Parses, normalizes, and contrast-checks a JSON theme package string.
pub fn parse_package_json(raw: &str) -> Result<ValidatedTheme, String> {
    if raw.len() > MAX_THEME_PACKAGE_BYTES {
        return Err(tr(
            "Theme JSON exceeds the 256 KiB limit.",
            "JSON темы превышает лимит 256 КБ.",
        )
        .to_owned());
    }
    let mut pkg: ThemePackage = serde_json::from_str(raw).map_err(|_| {
        tr(
            "Invalid theme JSON syntax or structure.",
            "Некорректный синтаксис или структура JSON темы.",
        )
        .to_owned()
    })?;

    if pkg.schema_version != THEME_SCHEMA_VERSION {
        return Err(format!(
            "{} ({})",
            tr(
                "Unsupported theme schema version",
                "Неподдерживаемая версия схемы темы",
            ),
            pkg.schema_version
        ));
    }

    pkg.name = clamp_chars(&pkg.name, 48);
    if pkg.name.is_empty() {
        return Err(tr(
            "Theme name cannot be empty.",
            "Название темы не может быть пустым.",
        )
        .to_owned());
    }
    pkg.id = clamp_chars(&pkg.id, 64);
    pkg.author = clamp_chars(&pkg.author, 48);
    pkg.description = clamp_chars(&pkg.description, 200);
    pkg.description_ru = clamp_chars(&pkg.description_ru, 200);
    pkg.license = clamp_chars(&pkg.license, 32);
    pkg.tags = pkg
        .tags
        .iter()
        .map(|t| clamp_chars(t, 24))
        .filter(|t| !t.is_empty())
        .take(6)
        .collect();

    if theme::find_ui_theme(&pkg.base_ui_theme).is_none() {
        pkg.base_ui_theme = theme::UI_THEMES[0].id.to_owned();
    }
    let base_built_in = theme::find(&pkg.base_palette).unwrap_or(&theme::BUILT_IN[0]);
    pkg.base_palette = base_built_in.id.to_owned();

    let mut resolved = base_built_in.theme;
    if let Some(dark) = pkg.dark {
        resolved.dark = dark;
    }
    pkg.dark = Some(resolved.dark);

    let mut normalized_colours = BTreeMap::new();
    for (key, value) in &pkg.colours {
        let Some(index) = token_index(key) else {
            return Err(format!(
                "{}: {key}",
                tr("Unknown colour token", "Неизвестный цветовой токен")
            ));
        };
        let Some(parsed) = theme::parse(value) else {
            return Err(format!(
                "{} {key}: {value}",
                tr("Invalid hex colour for", "Некорректный hex-цвет для")
            ));
        };
        if let Some(slot) = resolved.colour_mut(index) {
            *slot = parsed;
        }
        normalized_colours.insert(token_name(theme::Theme::NAMES[index]), theme::hex(parsed));
    }
    pkg.colours = normalized_colours;
    pkg.style_overrides = pkg.style_overrides.sanitized();

    let text_chat = contrast_ratio(resolved.text, resolved.chat);
    let text_panel = contrast_ratio(resolved.text, resolved.panel);
    let accent_btn = contrast_ratio(resolved.on_accent, resolved.accent);
    if text_chat < 2.0 || text_panel < 2.0 {
        return Err(tr(
            "Theme text is unreadable against the background (contrast below 2.0:1).",
            "Текст темы нечитаем на фоне (контраст ниже 2.0:1).",
        )
        .to_owned());
    }
    let min_contrast = text_chat.min(text_panel).min(accent_btn);
    let contrast_warning = (min_contrast < 4.5).then(|| {
        format!(
            "{} ({min_contrast:.1}:1)",
            tr(
                "Low text contrast detected",
                "Обнаружен низкий контраст текста",
            )
        )
    });

    Ok(ValidatedTheme {
        package: pkg,
        contrast_warning,
    })
}

/// Converts a validated [`ThemePackage`] into an installable [`theme::Custom`]
/// respecting the user's pre-install review switches.
pub fn to_custom(
    pkg: &ThemePackage,
    id: String,
    apply_palette: bool,
    apply_style: bool,
    apply_font: bool,
    fallback_theme: theme::Theme,
    fallback_ui_theme: &str,
) -> theme::Custom {
    let resolved_palette = if apply_palette {
        let base = theme::find(&pkg.base_palette).unwrap_or(&theme::BUILT_IN[0]);
        let mut t = base.theme;
        if let Some(dark) = pkg.dark {
            t.dark = dark;
        }
        for (key, value) in &pkg.colours {
            if let (Some(idx), Some(colour)) = (token_index(key), theme::parse(value))
                && let Some(slot) = t.colour_mut(idx)
            {
                *slot = colour;
            }
        }
        t
    } else {
        fallback_theme
    };

    let base_palette = if apply_palette {
        theme::find(&pkg.base_palette)
            .unwrap_or(&theme::BUILT_IN[0])
            .id
    } else {
        theme::BUILT_IN[0].id
    };

    let base_ui = if apply_style {
        theme::find_ui_theme(&pkg.base_ui_theme)
            .map(|ui| ui.id.to_owned())
            .unwrap_or_else(|| fallback_ui_theme.to_owned())
    } else {
        fallback_ui_theme.to_owned()
    };

    let mut overrides = if apply_style {
        pkg.style_overrides.sanitized()
    } else {
        StyleOverrides::default()
    };
    if !apply_font {
        overrides.font_family = None;
    } else if apply_font && overrides.font_family.is_none() {
        overrides.font_family = pkg.style_overrides.sanitized().font_family;
    }

    theme::Custom {
        id,
        name: pkg.name.clone(),
        base: base_palette,
        theme: resolved_palette,
        author: pkg.author.clone(),
        description: pkg.localized_description().to_owned(),
        base_ui_theme: Some(base_ui),
        style_overrides: overrides,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_import_round_trip_and_sanitization() {
        let mut custom = theme::Custom {
            id: "custom:1".into(),
            name: "Neon Graphite".into(),
            base: "yap",
            theme: theme::YAP,
            author: "Tester".into(),
            description: "Crisp dark graphite".into(),
            base_ui_theme: Some("midnight".into()),
            style_overrides: StyleOverrides {
                panel_radius: Some(99.0),
                card_radius: Some(12.0),
                button_radius: None,
                input_radius: Some(-5.0),
                panel_gap: Some(6.0),
                border_width: Some(1.5),
                avatar_radius_ratio: Some(0.5),
                compact_density: Some(true),
                show_dividers: Some(false),
                font_family: Some("  JetBrains\nMono ".into()),
            },
        };
        custom.style_overrides = custom.style_overrides.sanitized();
        let json = export_custom(&custom);
        let parsed = parse_package_json(&json).unwrap();
        assert_eq!(parsed.package.schema_version, THEME_SCHEMA_VERSION);
        assert_eq!(parsed.package.name, "Neon Graphite");
        assert_eq!(parsed.package.author, "Tester");
        assert_eq!(parsed.package.base_ui_theme, "midnight");
        assert_eq!(parsed.package.style_overrides.panel_radius, Some(24.0));
        assert_eq!(parsed.package.style_overrides.input_radius, Some(0.0));
        assert_eq!(
            parsed.package.style_overrides.font_family.as_deref(),
            Some("JetBrainsMono")
        );

        let rebuilt = to_custom(
            &parsed.package,
            "custom:2".into(),
            true,
            true,
            true,
            theme::YAP,
            "default",
        );
        assert_eq!(rebuilt.theme.chat, custom.theme.chat);
        assert_eq!(rebuilt.style_overrides.panel_radius, Some(24.0));
    }

    #[test]
    fn rejects_bad_schema_unreadable_contrast_and_invalid_tokens() {
        assert!(parse_package_json("{not json").is_err());
        assert!(parse_package_json(r#"{"schema_version": 99, "name": "Old"}"#).is_err());
        assert!(
            parse_package_json(
                r##"{"schema_version": 1, "name": "Invisible", "colours": {"chat": "#111111", "panel": "#111111", "text": "#131313"}}"##
            )
            .is_err()
        );
        assert!(
            parse_package_json(
                r##"{"schema_version": 1, "name": "BadTok", "colours": {"does-not-exist": "#ffffff"}}"##
            )
            .is_err()
        );

        // Low but >2.0 contrast should parse with non-fatal warning.
        let low = parse_package_json(
            r##"{"schema_version": 1, "name": "Dim", "colours": {"chat": "#222222", "panel": "#222222", "text": "#555555"}}"##,
        )
        .unwrap();
        assert!(low.contrast_warning.is_some());
    }

    #[test]
    fn respects_package_review_flags() {
        let json = export_custom(&theme::Custom {
            id: "t1".into(),
            name: "Pack One".into(),
            base: "yap",
            theme: theme::YAP,
            author: "A".into(),
            description: "Desc".into(),
            base_ui_theme: Some("system24".into()),
            style_overrides: StyleOverrides {
                font_family: Some("Fira Code".into()),
                panel_radius: Some(8.0),
                ..Default::default()
            },
        });
        let parsed = parse_package_json(&json).unwrap();
        let custom_no_font = to_custom(
            &parsed.package,
            "custom:9".into(),
            true,
            true,
            false,
            theme::YAP,
            "default",
        );
        assert_eq!(custom_no_font.style_overrides.font_family, None);
        assert_eq!(custom_no_font.style_overrides.panel_radius, Some(8.0));
    }
}
