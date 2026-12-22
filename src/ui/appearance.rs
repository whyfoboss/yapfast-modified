//! Appearance: themes hub (Installed, Marketplace with 30s preview trial,
//! Import/Export sharing, Builder with HSV+Alpha & style overrides), custom UI fonts,
//! application/tray icons, and per-slot custom sound controls.

use std::io::Read;

use super::*;

/// Assets managed by this installation. Portable packages only carry visual tokens.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct ThemeMedia {
    font: Option<String>,
    sounds: std::collections::BTreeMap<String, String>,
    #[serde(skip)]
    family: Option<String>,
}

impl ThemeMedia {
    fn is_empty(&self) -> bool {
        self.font.is_none() && self.sounds.is_empty()
    }

    pub(super) fn family(&self) -> Option<&str> {
        self.family.as_deref()
    }
}

/// A 30-second built-in theme preview. The saved layout stays untouched.
pub(super) struct ThemeTrial {
    id: &'static str,
    remaining_seconds: i32,
    timer: slint::Timer,
}

/// Interactive geometry/density overrides edited by the Theme Builder sliders.
pub(super) struct StyleSliders {
    pub(super) panel_radius: i32,
    pub(super) card_radius: i32,
    pub(super) button_radius: i32,
    pub(super) panel_gap: i32,
    pub(super) compact: bool,
    pub(super) dividers: bool,
}

impl Adapter {
    /// Updates taskbar & tray follow-theme icon previews without touching disk.
    fn sync_preview_icons(
        &self,
        window: &YapfastWindow,
        accent: slint::Color,
        on_accent: slint::Color,
    ) {
        if self.layout.app_icon == crate::icon::IconChoice::FollowTheme {
            crate::icon::preview_theme(window, accent, on_accent);
        }
        let tray_follows_theme = if self.layout.tray_uses_app_icon.unwrap_or(true) {
            self.layout.app_icon == crate::icon::IconChoice::FollowTheme
        } else {
            self.layout.tray_icon == crate::icon::IconChoice::FollowTheme
        };
        if tray_follows_theme {
            crate::tray::set_icon_theme(accent, on_accent);
        }
    }

    fn effective_active_font(&self) -> Option<String> {
        let (_, theme_font) = self.layout.effective_theme_style();
        self.layout
            .ui_font
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .or(theme_font.as_deref())
            .map(str::to_owned)
    }

    fn editor_font(&self, editor: &theme::Editor) -> Option<String> {
        self.layout
            .ui_font
            .as_ref()
            .filter(|font| !font.trim().is_empty())
            .or(self.editor_media.family.as_ref())
            .or(editor.style_overrides.font_family.as_ref())
            .cloned()
    }

    fn refresh_theme_sounds(&mut self) {
        self.sound_preview = None;
        let media = if self.theme_trial.is_some() {
            None
        } else if self.theme_editor.is_some() {
            Some(&self.editor_media)
        } else {
            self.layout.active_theme_media()
        };
        self.theme_sounds = media.map_or_else(custom_sounds::CustomSoundStore::default, |media| {
            custom_sounds::CustomSoundStore::load_theme(&self.root, &media.sounds)
        });
        self.sync_sound_overrides();
    }

    fn sync_sound_overrides(&self) {
        self.theme_sounds.sync_ringtones(&self.custom_sounds);
    }

    fn sync_editor_media(&self, window: &YapfastWindow) {
        let named = self
            .theme_editor
            .as_ref()
            .and_then(|editor| editor.style_overrides.font_family.as_deref());
        window.set_editor_font_name(
            self.editor_media
                .family
                .as_deref()
                .or(named)
                .unwrap_or("")
                .into(),
        );
        window.set_editor_font_set(self.editor_media.font.is_some() || named.is_some());
        window.set_editor_sounds(self.theme_sounds.theme_rows());
        window.set_editor_media_error(SharedString::default());
    }

    pub(super) fn pick_theme_font(&mut self, window: &YapfastWindow, path: &std::path::Path) {
        if self.theme_editor.is_none() {
            return;
        }
        match font::import_theme_font(&self.root, path) {
            Ok((file, family)) => {
                self.editor_media.font = Some(file);
                self.editor_media.family = Some(family);
                self.apply_editor_font(window);
            }
            Err(error) => window.set_editor_media_error(error.into()),
        }
    }

    pub(super) fn reset_theme_font(&mut self, window: &YapfastWindow) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        self.editor_media.font = None;
        self.editor_media.family = None;
        editor.style_overrides.font_family = None;
        self.apply_editor_font(window);
    }

    fn apply_editor_font(&self, window: &YapfastWindow) {
        if let Some(editor) = &self.theme_editor {
            editor
                .effective_style()
                .apply_with_font(window, self.editor_font(editor).as_deref());
            window.window().purge_caches();
            window.window().request_redraw();
            self.sync_editor_media(window);
        }
    }

    pub(super) fn pick_theme_sound(
        &mut self,
        window: &YapfastWindow,
        index: i32,
        path: &std::path::Path,
    ) {
        let Some(&slot) = usize::try_from(index)
            .ok()
            .and_then(|index| custom_sounds::CustomSoundSlot::ALL.get(index))
        else {
            return;
        };
        if self.theme_editor.is_none() {
            return;
        }
        match custom_sounds::import_theme_sound(&self.root, path, slot) {
            Ok(file) => {
                self.editor_media.sounds.insert(slot.key().to_owned(), file);
                self.refresh_theme_sounds();
                self.sync_editor_media(window);
            }
            Err(error) => window.set_editor_media_error(error.into()),
        }
    }

    pub(super) fn reset_theme_sound(&mut self, window: &YapfastWindow, index: i32) {
        let Some(&slot) = usize::try_from(index)
            .ok()
            .and_then(|index| custom_sounds::CustomSoundSlot::ALL.get(index))
        else {
            return;
        };
        if self.theme_editor.is_none() {
            return;
        }
        self.editor_media.sounds.remove(slot.key());
        self.refresh_theme_sounds();
        self.sync_editor_media(window);
    }

    pub(super) fn restore_theme_font(layout: &mut Layout, root: &std::path::Path) {
        if let Some(media) = layout
            .theme
            .as_deref()
            .and_then(|id| layout.theme_media.get_mut(id))
        {
            media.family = media
                .font
                .as_deref()
                .and_then(|file| font::load_theme_font(root, file));
        }
    }

    pub(super) fn active_theme_sound_store(
        layout: &Layout,
        root: &std::path::Path,
    ) -> custom_sounds::CustomSoundStore {
        layout
            .active_theme_media()
            .map_or_else(custom_sounds::CustomSoundStore::default, |media| {
                custom_sounds::CustomSoundStore::load_theme(root, &media.sounds)
            })
    }

    /// Chooses a custom visual/layout UI theme (`Default`, `Dark+`, etc.),
    /// applying its geometry tokens and signature default palette.
    pub(super) fn choose_ui_theme(&mut self, window: &YapfastWindow, id: &str) -> bool {
        self.cancel_theme_trial(window);
        let Some(ui) = theme::find_ui_theme(id) else {
            return false;
        };
        self.cancel_nav_transition(window);
        let compact_cards_changed =
            (self.layout.ui_theme.as_deref() == Some("dark-plus")) != (ui.id == "dark-plus");
        self.layout.ui_theme = Some(ui.id.to_owned());
        self.restyle |= compact_cards_changed;
        window.set_ui_theme_id(ui.id.into());
        let (chosen_id, chosen) = Self::builtin_palette(window, ui);
        let chosen_id = chosen_id.to_owned();
        self.layout.theme = Some(chosen_id.clone());
        self.refresh_theme_sounds();
        let (style, _) = self.layout.effective_theme_style();
        let active_font = self.effective_active_font();
        style.apply_with_font(window, active_font.as_deref());
        window.set_ui_font_name(active_font.as_deref().unwrap_or("").into());
        window.set_theme_id(chosen_id.as_str().into());
        self.set_theme(window, &chosen);
        if compact_cards_changed && self.restyle {
            self.refresh(window);
        }
        self.layout.write(&self.root);
        self.layout.apply_icons(&self.root, window, true);
        super::games::sync_media_player(self, window);
        true
    }

    fn builtin_palette(
        window: &YapfastWindow,
        ui: &theme::UiTheme,
    ) -> (&'static str, theme::Theme) {
        let id = if ui.id == "default" && !window.global::<yapfast_ui::ClientStyle>().get_enabled()
        {
            "yap"
        } else {
            ui.default_palette
        };
        let palette = theme::find(id).unwrap_or(&theme::BUILT_IN[0]);
        (
            palette.id,
            theme::adapt_for_ui(Some(ui.id), palette.id, palette.theme),
        )
    }

    /// Shows the window in a colour palette, built in or the person's own,
    /// keeping whichever custom UI theme is active (or a custom theme's overrides).
    pub(super) fn choose_theme(&mut self, window: &YapfastWindow, id: &str) -> bool {
        self.cancel_theme_trial(window);
        let Some((id, chosen)) =
            theme::lookup(id, &self.layout.custom_themes).map(|(id, theme)| (id.to_owned(), theme))
        else {
            return false;
        };
        self.cancel_nav_transition(window);
        self.layout.theme = Some(id.clone());
        Self::restore_theme_font(&mut self.layout, &self.root);
        self.refresh_theme_sounds();
        let custom_ui = self
            .layout
            .custom_themes
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.base_ui_theme.clone());
        if let Some(ref ui_id) = custom_ui {
            window.set_ui_theme_id(ui_id.as_str().into());
        } else {
            let ui_id = theme::chosen_ui_theme(self.layout.ui_theme.as_deref()).id;
            window.set_ui_theme_id(ui_id.into());
        }
        let ui_ref = custom_ui.as_deref().or(self.layout.ui_theme.as_deref());
        let chosen = theme::adapt_for_ui(ui_ref, &id, chosen);
        window.set_theme_id(id.as_str().into());
        let (style, _) = self.layout.effective_theme_style();
        let active_font = self.effective_active_font();
        style.apply_with_font(window, active_font.as_deref());
        window.set_ui_font_name(active_font.as_deref().unwrap_or("").into());
        self.set_theme(window, &chosen);
        self.layout.write(&self.root);
        self.layout.apply_icons(&self.root, window, true);
        super::games::sync_media_player(self, window);
        true
    }

    /// Shows the window in another theme's colours, building again what
    /// carries the old mention colour in its markup: message rows, the
    /// topic, pins and search results.
    pub(super) fn set_theme(&mut self, window: &YapfastWindow, theme: &theme::Theme) {
        self.overlay.apply_theme(theme);
        self.popout.apply_theme(theme);
        if theme.apply(window) {
            self.restyle_mentions();
            self.refresh(window);
        }
    }

    /// Marks for building again, at the next refresh, what carries the
    /// mention colour in its markup.
    pub(super) fn restyle_mentions(&mut self) {
        self.restyle = true;
        self.topic_shown = None;
        self.models.pins.clear();
        self.models.search_results.clear();
    }

    // -------------------------------------------------------------------------
    // UI Font Controls
    // -------------------------------------------------------------------------

    /// Lazily populates installed font families when Appearance opens so startup
    /// stays fast and zero-cost when Appearance is not visited.
    pub(super) fn ensure_fonts_loaded(&mut self, window: &YapfastWindow) {
        if self.fonts_loaded {
            return;
        }
        self.fonts_loaded = true;
        self.available_fonts = font::list_available_families();
        self.sync_font_ui_state(window);
    }

    pub(super) fn sync_font_ui_state(&self, window: &YapfastWindow) {
        let mut options = vec![SharedString::from(super::i18n::tr(
            "Default (Theme / System)",
            "По умолчанию (тема / система)",
        ))];
        for family in &self.available_fonts {
            options.push(family.as_str().into());
        }
        if let Some(current) = self.layout.ui_font.as_deref().filter(|f| !f.is_empty())
            && !options.iter().any(|opt| opt.as_str() == current)
        {
            options.push(current.into());
        }
        let selected = self
            .layout
            .ui_font
            .as_deref()
            .filter(|f| !f.is_empty())
            .and_then(|current| options.iter().position(|opt| opt.as_str() == current))
            .unwrap_or(0);
        window.set_available_fonts(ModelRc::new(VecModel::from(options)));
        window.set_ui_font_index(selected as i32);
        let active = self.effective_active_font();
        window.set_ui_font_name(active.as_deref().unwrap_or("").into());
    }

    pub(super) fn choose_ui_font(&mut self, window: &YapfastWindow, index: i32) {
        if index <= 0 {
            self.layout.ui_font = None;
            self.layout.ui_font_file = None;
            font::clear_custom_font_files(&self.root);
        } else {
            let idx = (index - 1) as usize;
            let Some(family) = self.available_fonts.get(idx).cloned() else {
                return;
            };
            self.layout.ui_font = Some(family);
            self.layout.ui_font_file = None;
            font::clear_custom_font_files(&self.root);
        }
        window.set_font_error(SharedString::default());
        self.layout.apply_appearance(window);
        window.window().purge_caches();
        window.window().request_redraw();
        self.sync_font_ui_state(window);
        self.layout.write(&self.root);
    }

    pub(super) fn apply_picked_font_file(
        &mut self,
        window: &YapfastWindow,
        picked: &std::path::Path,
    ) {
        match font::import_custom_font(&self.root, picked) {
            Ok((stored_name, family)) => {
                self.layout.ui_font_file = Some(stored_name);
                self.layout.ui_font = Some(family.clone());
                if !self
                    .available_fonts
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case(&family))
                {
                    self.available_fonts.push(family);
                    self.available_fonts
                        .sort_by_cached_key(|name| name.to_ascii_lowercase());
                }
                window.set_font_error(SharedString::default());
                self.layout.apply_appearance(window);
                window.window().purge_caches();
                window.window().request_redraw();
                self.sync_font_ui_state(window);
                self.layout.write(&self.root);
            }
            Err(err) => {
                window.set_font_error(err.into());
            }
        }
    }

    pub(super) fn reset_ui_font(&mut self, window: &YapfastWindow) {
        self.layout.ui_font = None;
        self.layout.ui_font_file = None;
        font::clear_custom_font_files(&self.root);
        window.set_font_error(SharedString::default());
        self.layout.apply_appearance(window);
        window.window().purge_caches();
        window.window().request_redraw();
        self.sync_font_ui_state(window);
        self.layout.write(&self.root);
    }

    // -------------------------------------------------------------------------
    // Theme Builder (Create / Edit + StyleOverrides + HSV/Alpha Picker)
    // -------------------------------------------------------------------------

    pub(super) fn sync_editor_base_options(&self, window: &YapfastWindow) {
        let names: Vec<SharedString> = theme::UI_THEMES
            .iter()
            .map(|ui| match ui.id {
                "default" => super::i18n::tr("Default", "Стандартная").into(),
                _ => ui.name.into(),
            })
            .collect();
        window.set_theme_base_ui_options(ModelRc::new(VecModel::from(names)));
    }

    fn sync_selected_colour_ui(&self, window: &YapfastWindow, editor: &theme::Editor) {
        let idx = editor
            .selected_colour
            .min(theme::Theme::NAMES.len().saturating_sub(1));
        let colour = editor.theme.colour(idx).unwrap_or(theme::YAP.accent);
        let (h, s, v, a) = theme::rgb_to_hsva(colour);
        window.set_selected_colour_index(idx as i32);
        window.set_selected_colour_name(theme::Theme::NAMES[idx].replace('_', "-").into());
        window.set_selected_colour_value(colour);
        window.set_selected_colour_hex(theme::hex(colour).into());
        window.set_picker_h(h);
        window.set_picker_s(s);
        window.set_picker_v(v);
        window.set_picker_a(a);
    }

    fn sync_editor_contrast(&self, window: &YapfastWindow, theme: &theme::Theme) {
        let (summary, warning) = super::theme_pkg::contrast_summary(theme, super::i18n::is_ru());
        window.set_theme_contrast_summary(summary.into());
        window.set_theme_contrast_warning(warning);
    }

    fn sync_editor_ui(&self, window: &YapfastWindow, editor: &theme::Editor) {
        self.sync_editor_base_options(window);
        window.set_theme_author(editor.author.as_str().into());
        window.set_theme_description(editor.description.as_str().into());
        let base_ui_idx = theme::UI_THEMES
            .iter()
            .position(|ui| ui.id == editor.base_ui_theme)
            .unwrap_or(0);
        window.set_theme_base_ui_index(base_ui_idx as i32);
        let style = editor.effective_style();
        window.set_override_panel_radius(style.panel_radius.round() as i32);
        window.set_override_card_radius(style.card_radius.round() as i32);
        window.set_override_button_radius(style.button_radius.round() as i32);
        window.set_override_panel_gap(style.panel_gap.round() as i32);
        window.set_override_compact(style.compact_density);
        window.set_override_dividers(style.show_dividers);
        self.sync_selected_colour_ui(window, editor);
        self.sync_editor_contrast(window, &editor.theme);
    }

    /// Opens the editor on a copy of the theme shown, which the person can
    /// swap for any other.
    pub(super) fn new_theme(&mut self, window: &YapfastWindow) {
        self.cancel_theme_trial(window);
        let current = window.get_theme_id();
        let starts: Vec<_> = theme::starts(&self.layout.custom_themes).collect();
        let index = starts
            .iter()
            .position(|start| start.id == current.as_str())
            .unwrap_or(0);
        let names: Vec<SharedString> = starts.iter().map(|start| start.name.into()).collect();
        let (base, start) = (starts[index].base, starts[index].theme);
        window.set_theme_name(copy_name(starts[index].name).into());
        window.set_theme_starts(ModelRc::new(VecModel::from(names)));
        window.set_theme_start(index as i32);
        let mut editor = theme::Editor::new(None, base, start);
        editor.base_ui_theme = theme::chosen_ui_theme(self.layout.ui_theme.as_deref())
            .id
            .to_owned();
        self.open_theme_editor(window, editor);
    }

    /// Opens the editor on one of the person's own themes.
    pub(super) fn edit_theme(&mut self, window: &YapfastWindow, id: &str) {
        self.cancel_theme_trial(window);
        let Some(custom) = self
            .layout
            .custom_themes
            .iter()
            .find(|custom| custom.id == id)
        else {
            return;
        };
        window.set_theme_name(custom.name.as_str().into());
        let editor = theme::Editor::from_custom(custom);
        self.open_theme_editor(window, editor);
    }

    fn open_theme_editor(&mut self, window: &YapfastWindow, editor: theme::Editor) {
        self.editor_media_epoch = self.editor_media_epoch.wrapping_add(1);
        self.editor_media = editor
            .editing
            .as_deref()
            .and_then(|id| self.layout.theme_media.get(id))
            .cloned()
            .unwrap_or_default();
        self.editor_media.family = self
            .editor_media
            .font
            .as_deref()
            .and_then(|file| font::load_theme_font(&self.root, file));
        window.set_theme_editing_saved(editor.editing.is_some());
        window.set_theme_dark(editor.theme.dark);
        window.set_theme_colours(editor.rows());
        window.set_theme_can_save(true);
        window.set_appearance_tab(3);
        window.set_theme_editor(true);
        self.sync_editor_ui(window, &editor);
        let style = editor.effective_style();
        let active_font = self.editor_font(&editor);
        style.apply_with_font(window, active_font.as_deref());
        let preview_theme = editor.theme;
        self.theme_editor = Some(editor);
        self.refresh_theme_sounds();
        self.sync_editor_media(window);
        self.set_theme(window, &preview_theme);
    }

    /// The new theme starts again from another, and takes its name too
    /// unless the person named it.
    pub(super) fn theme_start_chosen(&mut self, window: &YapfastWindow, index: i32) {
        let custom = &self.layout.custom_themes;
        let start = |index: i32| {
            let index = usize::try_from(index).ok()?;
            theme::starts(custom)
                .nth(index)
                .map(|start| (start.base, start.theme, copy_name(start.name)))
        };
        let (Some(editor), Some((base, theme, name))) = (self.theme_editor.as_mut(), start(index))
        else {
            return;
        };
        let named = start(window.get_theme_start())
            .is_none_or(|(_, _, before)| before != window.get_theme_name().as_str());
        if !named {
            window.set_theme_name(name.into());
        }
        let prev_icons = (editor.theme.accent, editor.theme.on_accent);
        editor.restart(base, theme);
        window.set_theme_start(index);
        window.set_theme_dark(theme.dark);
        window.set_theme_can_save(true);
        let editor_ref = self.theme_editor.as_ref().unwrap();
        self.sync_selected_colour_ui(window, editor_ref);
        self.sync_editor_contrast(window, &theme);
        self.set_theme(window, &theme);
        if (theme.accent, theme.on_accent) != prev_icons {
            self.sync_preview_icons(window, theme.accent, theme.on_accent);
        }
    }

    /// A colour's field changed: the window shows it at once if it's a colour.
    pub(super) fn theme_colour_edited(&mut self, window: &YapfastWindow, index: i32, text: &str) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        let prev_icons = (editor.theme.accent, editor.theme.on_accent);
        let idx = usize::try_from(index).ok();
        let changed = idx.is_some_and(|i| editor.edit(i, text));
        if let Some(i) = idx {
            editor.selected_colour = i;
        }
        let valid = editor.valid();
        let theme = editor.theme;
        window.set_theme_can_save(valid);
        let editor_ref = self.theme_editor.as_ref().unwrap();
        self.sync_selected_colour_ui(window, editor_ref);
        self.sync_editor_contrast(window, &theme);
        if changed {
            self.set_theme(window, &theme);
            if (theme.accent, theme.on_accent) != prev_icons {
                self.sync_preview_icons(window, theme.accent, theme.on_accent);
            }
        }
    }

    pub(super) fn select_theme_colour(&mut self, window: &YapfastWindow, index: i32) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        if idx >= theme::Theme::NAMES.len() {
            return;
        }
        editor.selected_colour = idx;
        let editor_ref = self.theme_editor.as_ref().unwrap();
        self.sync_selected_colour_ui(window, editor_ref);
    }

    pub(super) fn theme_colour_hsva_changed(
        &mut self,
        window: &YapfastWindow,
        index: i32,
        h: f32,
        s: f32,
        v: f32,
        a: f32,
    ) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        let Ok(idx) = usize::try_from(index) else {
            return;
        };
        let prev_icons = (editor.theme.accent, editor.theme.on_accent);
        editor.selected_colour = idx;
        let changed = editor.set_hsva(idx, h, s, v, a);
        let valid = editor.valid();
        let theme = editor.theme;
        window.set_theme_can_save(valid);
        let colour = theme.colour(idx).unwrap_or(theme::YAP.accent);
        window.set_selected_colour_index(idx as i32);
        window.set_selected_colour_name(theme::Theme::NAMES[idx].replace('_', "-").into());
        window.set_selected_colour_value(colour);
        window.set_selected_colour_hex(theme::hex(colour).into());
        window.set_picker_h(h.clamp(0.0, 360.0));
        window.set_picker_s(s.clamp(0.0, 1.0));
        window.set_picker_v(v.clamp(0.0, 1.0));
        window.set_picker_a(a.clamp(0.0, 1.0));
        self.sync_editor_contrast(window, &theme);
        if changed {
            self.set_theme(window, &theme);
            if (theme.accent, theme.on_accent) != prev_icons {
                self.sync_preview_icons(window, theme.accent, theme.on_accent);
            }
        }
    }

    pub(super) fn theme_author_edited(&mut self, text: &str) {
        if let Some(editor) = self.theme_editor.as_mut() {
            editor.author = text.trim().to_owned();
        }
    }

    pub(super) fn theme_description_edited(&mut self, text: &str) {
        if let Some(editor) = self.theme_editor.as_mut() {
            editor.description = text.trim().to_owned();
        }
    }

    pub(super) fn theme_base_ui_chosen(&mut self, window: &YapfastWindow, index: i32) {
        let Some(ui) = usize::try_from(index)
            .ok()
            .and_then(|i| theme::UI_THEMES.get(i))
        else {
            return;
        };
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        editor.base_ui_theme = ui.id.to_owned();
        let style = editor.effective_style();
        let theme = theme::adapt_for_ui(Some(ui.id), editor.base, editor.theme);
        let editor_ref = self.theme_editor.as_ref().unwrap();
        self.sync_editor_ui(window, editor_ref);
        let active_font = self.editor_font(editor_ref);
        style.apply_with_font(window, active_font.as_deref());
        self.set_theme(window, &theme);
        super::games::sync_media_player(self, window);
    }

    pub(super) fn theme_style_override_changed(
        &mut self,
        window: &YapfastWindow,
        sliders: StyleSliders,
    ) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        editor.style_overrides.panel_radius = Some(sliders.panel_radius as f32);
        editor.style_overrides.card_radius = Some(sliders.card_radius as f32);
        editor.style_overrides.button_radius = Some(sliders.button_radius as f32);
        editor.style_overrides.panel_gap = Some(sliders.panel_gap as f32);
        editor.style_overrides.compact_density = Some(sliders.compact);
        editor.style_overrides.show_dividers = Some(sliders.dividers);
        editor.style_overrides = editor.style_overrides.sanitized();
        let style = editor.effective_style();
        let active_font = self.editor_font(self.theme_editor.as_ref().unwrap());
        style.apply_with_font(window, active_font.as_deref());
    }

    pub(super) fn reset_theme_style_overrides(&mut self, window: &YapfastWindow) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        let font_family = editor.style_overrides.font_family.take();
        editor.style_overrides = theme_pkg::StyleOverrides {
            font_family,
            ..Default::default()
        };
        let style = editor.effective_style();
        let editor_ref = self.theme_editor.as_ref().unwrap();
        self.sync_editor_ui(window, editor_ref);
        let active_font = self.editor_font(editor_ref);
        style.apply_with_font(window, active_font.as_deref());
    }

    pub(super) fn theme_dark_toggled(&mut self, window: &YapfastWindow, dark: bool) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        editor.theme.dark = dark;
        let theme = editor.theme;
        self.set_theme(window, &theme);
    }

    /// Keeps the theme as edited, among the person's own, and chooses it.
    pub(super) fn save_theme(&mut self, window: &YapfastWindow) {
        let Some(editor) = self.theme_editor.take_if(|editor| editor.valid()) else {
            return;
        };
        let name = match window.get_theme_name().trim() {
            "" => super::i18n::tr("My theme", "Моя тема").to_owned(),
            name => name.to_owned(),
        };
        let author = window.get_theme_author().trim().to_owned();
        let description = window.get_theme_description().trim().to_owned();
        let overrides = editor.style_overrides.sanitized();
        let base_ui_theme = (!overrides.is_empty()
            || editor.base_ui_theme != theme::chosen_ui_theme(self.layout.ui_theme.as_deref()).id)
            .then_some(editor.base_ui_theme);

        let custom = &mut self.layout.custom_themes;
        let saved = editor
            .editing
            .as_ref()
            .and_then(|id| custom.iter_mut().find(|custom| custom.id == *id));
        let id = match saved {
            Some(saved) => {
                saved.name = name;
                saved.theme = editor.theme;
                saved.author = author;
                saved.description = description;
                saved.base_ui_theme = base_ui_theme;
                saved.style_overrides = overrides;
                saved.id.clone()
            }
            None => {
                let id = theme::new_id(custom);
                custom.push(theme::Custom {
                    id: id.clone(),
                    name,
                    base: editor.base,
                    theme: editor.theme,
                    author,
                    description,
                    base_ui_theme,
                    style_overrides: overrides,
                });
                id
            }
        };
        close_theme_editor(window);
        let media = std::mem::take(&mut self.editor_media);
        if media.is_empty() {
            self.layout.theme_media.remove(&id);
        } else {
            self.layout.theme_media.insert(id.clone(), media);
        }
        window.set_themes(theme::cards(&self.layout.custom_themes));
        self.refresh_marketplace_model(window);
        self.choose_theme(window, &id);
    }

    /// Closes the editor and shows the theme from before it opened.
    pub(super) fn cancel_theme(&mut self, window: &YapfastWindow) {
        if self.theme_editor.take().is_some() {
            self.editor_media = ThemeMedia::default();
            self.refresh_theme_sounds();
            close_theme_editor(window);
            self.layout.apply_appearance(window);
            super::games::sync_media_player(self, window);
            self.restyle_mentions();
            self.refresh(window);
            self.layout.apply_icons(&self.root, window, false);
        }
    }

    /// Deletes the theme being edited. If it was the chosen one, Yap shows.
    pub(super) fn delete_theme(&mut self, window: &YapfastWindow) {
        let Some(editor) = self.theme_editor.take() else {
            return;
        };
        self.editor_media = ThemeMedia::default();
        close_theme_editor(window);
        if let Some(id) = editor.editing {
            self.layout.theme_media.remove(&id);
            self.layout.custom_themes.retain(|custom| custom.id != id);
        }
        window.set_themes(theme::cards(&self.layout.custom_themes));
        self.refresh_marketplace_model(window);
        let (id, _) = theme::chosen(self.layout.theme.as_deref(), &self.layout.custom_themes);
        let id = id.to_owned();
        self.choose_theme(window, &id);
    }

    // -------------------------------------------------------------------------
    // Export / Import / Clipboard / URL Sharing
    // -------------------------------------------------------------------------

    pub(super) fn active_theme_json(&self, window: &YapfastWindow, from_editor: bool) -> String {
        if from_editor && let Some(editor) = self.theme_editor.as_ref() {
            let raw_name = window.get_theme_name();
            let raw_author = window.get_theme_author();
            let raw_desc = window.get_theme_description();
            let name = match raw_name.trim() {
                "" => super::i18n::tr("My theme", "Моя тема"),
                name => name,
            };
            return theme_pkg::export_active(theme_pkg::ExportInput {
                id: editor.editing.as_deref().unwrap_or(""),
                name,
                author: raw_author.trim(),
                description: raw_desc.trim(),
                base_ui_theme: &editor.base_ui_theme,
                base_palette: editor.base,
                palette: &editor.theme,
                style_overrides: editor.style_overrides.clone(),
            });
        }

        let current_id = self.layout.theme.as_deref().unwrap_or("");
        if let Some(custom) = self
            .layout
            .custom_themes
            .iter()
            .find(|c| c.id == current_id)
        {
            return theme_pkg::export_custom(custom);
        }
        let ui = theme::chosen_ui_theme(self.layout.ui_theme.as_deref());
        let (id, active) = theme::chosen(self.layout.theme.as_deref(), &self.layout.custom_themes);
        let name = theme::find(id).map_or(id, |b| b.name);
        theme_pkg::export_active(theme_pkg::ExportInput {
            id,
            name,
            author: "",
            description: "",
            base_ui_theme: ui.id,
            base_palette: id,
            palette: &active,
            style_overrides: theme_pkg::StyleOverrides::default(),
        })
    }

    pub(super) fn export_theme_to_path(
        &mut self,
        window: &YapfastWindow,
        path: &std::path::Path,
        from_editor: bool,
    ) {
        let json = self.active_theme_json(window, from_editor);
        match std::fs::write(path, json) {
            Ok(()) => {
                window.set_theme_io_error(SharedString::default());
                window.set_theme_io_status(
                    super::i18n::tr("Theme exported to file.", "Тема экспортирована в файл.")
                        .into(),
                );
            }
            Err(err) => {
                window.set_theme_io_status(SharedString::default());
                window.set_theme_io_error(
                    format!(
                        "{}: {err}",
                        super::i18n::tr(
                            "Failed to write theme file",
                            "Не удалось записать файл темы"
                        )
                    )
                    .into(),
                );
            }
        }
    }

    pub(super) fn copy_current_theme_json(&mut self, window: &YapfastWindow) {
        let json = self.active_theme_json(window, false);
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(json)) {
            Ok(()) => {
                window.set_theme_io_error(SharedString::default());
                window.set_theme_io_status(
                    super::i18n::tr(
                        "Theme JSON copied to clipboard.",
                        "JSON темы скопирован в буфер обмена.",
                    )
                    .into(),
                );
            }
            Err(_) => {
                window.set_theme_io_status(SharedString::default());
                window.set_theme_io_error(
                    super::i18n::tr(
                        "Clipboard is unavailable on this desktop session.",
                        "Буфер обмена недоступен в текущей сессии.",
                    )
                    .into(),
                );
            }
        }
    }

    pub(super) fn paste_theme_clipboard(&mut self, window: &YapfastWindow) {
        match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
            Ok(text) => {
                window.set_import_theme_text(text.as_str().into());
                self.import_theme_json_str(window, &text);
            }
            Err(_) => {
                window.set_theme_io_status(SharedString::default());
                window.set_theme_io_error(
                    super::i18n::tr(
                        "Clipboard does not contain readable theme text.",
                        "В буфере обмена нет текста темы.",
                    )
                    .into(),
                );
            }
        }
    }

    pub(super) fn import_theme_json_str(&mut self, window: &YapfastWindow, raw: &str) -> bool {
        self.cancel_theme_trial(window);
        match theme_pkg::parse_package_json(raw) {
            Ok(valid) => {
                let id = theme::new_id(&self.layout.custom_themes);
                let fallback_ui = theme::chosen_ui_theme(self.layout.ui_theme.as_deref()).id;
                let (_, fallback_theme) =
                    theme::chosen(self.layout.theme.as_deref(), &self.layout.custom_themes);
                let custom = theme_pkg::to_custom(
                    &valid.package,
                    id.clone(),
                    true,
                    true,
                    true,
                    fallback_theme,
                    fallback_ui,
                );
                let imported_name = custom.name.clone();
                self.layout.custom_themes.push(custom);
                window.set_themes(theme::cards(&self.layout.custom_themes));
                self.refresh_marketplace_model(window);
                self.choose_theme(window, &id);
                window.set_import_theme_text(SharedString::default());
                window.set_theme_io_error(SharedString::default());
                let mut status = format!(
                    "{}: {imported_name}",
                    super::i18n::tr("Imported theme", "Импортирована тема")
                );
                if let Some(warn) = valid.contrast_warning {
                    status.push_str(" (");
                    status.push_str(&warn);
                    status.push(')');
                }
                window.set_theme_io_status(status.into());
                true
            }
            Err(err) => {
                window.set_theme_io_status(SharedString::default());
                window.set_theme_io_error(err.into());
                false
            }
        }
    }

    pub(super) fn import_theme_from_file(
        &mut self,
        window: &YapfastWindow,
        picked: &std::path::Path,
    ) {
        let Ok(file) = std::fs::File::open(picked) else {
            window.set_theme_io_status(SharedString::default());
            window.set_theme_io_error(
                super::i18n::tr(
                    "Could not open selected theme file.",
                    "Не удалось открыть выбранный файл темы.",
                )
                .into(),
            );
            return;
        };
        let mut buf = Vec::new();
        if file
            .take((theme_pkg::MAX_THEME_PACKAGE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            window.set_theme_io_error(
                super::i18n::tr("Failed reading theme file.", "Ошибка чтения файла темы.").into(),
            );
            return;
        }
        if buf.len() > theme_pkg::MAX_THEME_PACKAGE_BYTES {
            window.set_theme_io_error(
                super::i18n::tr(
                    "Theme JSON exceeds the 256 KiB limit.",
                    "JSON темы превышает лимит 256 КБ.",
                )
                .into(),
            );
            return;
        }
        match String::from_utf8(buf) {
            Ok(text) => {
                self.import_theme_json_str(window, &text);
            }
            Err(_) => {
                window.set_theme_io_error(
                    super::i18n::tr("Theme file is not valid UTF-8.", "Файл темы не в UTF-8.")
                        .into(),
                );
            }
        }
    }

    pub(super) fn import_theme_from_url(&mut self, window: &YapfastWindow, raw_url: &str) {
        #[cfg(feature = "discord")]
        {
            if let Err(err) = yapfast_core::yapfast_discord::themes_catalog::validate_url(raw_url) {
                window.set_theme_io_status(SharedString::default());
                window.set_theme_io_error(err.to_string().into());
                return;
            }
            window.set_theme_io_error(SharedString::default());
            window.set_theme_io_status(
                super::i18n::tr("Downloading theme JSON...", "Загрузка JSON темы...").into(),
            );
            let url = raw_url.trim().to_owned();
            let (tx, rx) = tokio::sync::oneshot::channel();
            drop(self.runtime.spawn(async move {
                let _ = tx.send(
                    yapfast_core::yapfast_discord::themes_catalog::fetch_theme_url(&url).await,
                );
            }));
            let weak_adapter = self.weak.clone();
            let weak_window = window.as_weak();
            let _ = slint::spawn_local(async move {
                if let Ok(res) = rx.await
                    && let (Some(adapter), Some(window)) =
                        (weak_adapter.upgrade(), weak_window.upgrade())
                {
                    let mut adapter = adapter.borrow_mut();
                    match res {
                        Ok(json) => {
                            if adapter.import_theme_json_str(&window, &json) {
                                window.set_import_theme_url(SharedString::default());
                            }
                        }
                        Err(err) => {
                            window.set_theme_io_status(SharedString::default());
                            window.set_theme_io_error(err.to_string().into());
                        }
                    }
                }
            });
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = raw_url;
            window.set_theme_io_status(SharedString::default());
            window.set_theme_io_error(
                super::i18n::tr(
                    "URL theme import requires the discord network feature.",
                    "Импорт по URL требует сборки с модулем Discord.",
                )
                .into(),
            );
        }
    }

    // -------------------------------------------------------------------------
    // Marketplace & 30-Second Preview Trial
    // -------------------------------------------------------------------------

    pub(super) fn refresh_marketplace_model(&self, window: &YapfastWindow) {
        let query = self.marketplace_query.trim().to_lowercase();
        let cards: Vec<_> = theme::ui_theme_cards()
            .iter()
            .filter(|card| {
                query.is_empty()
                    || [&card.id, &card.name, &card.tagline, &card.description]
                        .iter()
                        .any(|value| value.to_lowercase().contains(&query))
            })
            .collect();
        window.set_marketplace_themes(ModelRc::new(VecModel::from(cards)));
    }

    pub(super) fn marketplace_search(&mut self, window: &YapfastWindow, query: &str) {
        self.marketplace_query = query.to_owned();
        self.refresh_marketplace_model(window);
    }

    pub(super) fn review_marketplace_theme(&mut self, window: &YapfastWindow, id: &str) {
        let Some(card) = theme::ui_theme_cards().iter().find(|card| card.id == id) else {
            return;
        };
        window.set_review_theme_id(card.id);
        window.set_review_theme_name(card.name);
        window.set_review_theme_description(card.description);
    }

    pub(super) fn close_marketplace_review(&mut self, window: &YapfastWindow) {
        window.set_review_theme_id(SharedString::default());
    }

    pub(super) fn start_theme_trial(&mut self, window: &YapfastWindow, id: &str) {
        let Some(ui) = theme::find_ui_theme(id) else {
            return;
        };
        self.cancel_theme_trial(window);
        if self.theme_editor.is_some() {
            self.cancel_theme(window);
        }
        self.cancel_nav_transition(window);
        self.sound_preview = None;
        self.theme_sounds.clear();
        self.sync_sound_overrides();
        let (palette_id, palette) = Self::builtin_palette(window, ui);
        let font = self.layout.ui_font.as_deref();
        window.set_ui_theme_id(ui.id.into());
        window.set_theme_id(palette_id.into());
        ui.style.apply_with_font(window, font);
        window.set_ui_font_name(font.unwrap_or("").into());
        self.restyle_mentions();
        self.set_theme(window, &palette);
        self.refresh(window);
        self.sync_preview_icons(window, palette.accent, palette.on_accent);
        super::games::sync_media_player(self, window);

        window.set_theme_trial_name(ui.name.into());
        window.set_theme_trial_seconds(30);
        window.set_theme_trial_active(true);

        let timer = slint::Timer::default();
        let weak_adapter = self.weak.clone();
        let weak_window = window.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                if let (Some(adapter), Some(window)) =
                    (weak_adapter.upgrade(), weak_window.upgrade())
                {
                    adapter.borrow_mut().tick_theme_trial(&window);
                }
            },
        );

        self.theme_trial = Some(ThemeTrial {
            id: ui.id,
            remaining_seconds: 30,
            timer,
        });
    }

    fn tick_theme_trial(&mut self, window: &YapfastWindow) {
        let expired = if let Some(trial) = self.theme_trial.as_mut() {
            trial.remaining_seconds -= 1;
            let left = trial.remaining_seconds;
            if left > 0 {
                window.set_theme_trial_seconds(left);
                false
            } else {
                true
            }
        } else {
            false
        };
        if expired {
            self.cancel_theme_trial(window);
        }
    }

    pub(super) fn keep_theme_trial(&mut self, window: &YapfastWindow) {
        let Some(trial) = self.theme_trial.take() else {
            return;
        };
        trial.timer.stop();
        window.set_theme_trial_active(false);
        self.choose_ui_theme(window, trial.id);
        self.close_marketplace_review(window);
    }

    pub(super) fn cancel_theme_trial(&mut self, window: &YapfastWindow) {
        let Some(trial) = self.theme_trial.take() else {
            return;
        };
        trial.timer.stop();
        window.set_theme_trial_active(false);
        self.refresh_theme_sounds();
        self.layout.apply_appearance(window);
        self.restyle_mentions();
        self.refresh(window);
        self.layout.apply_icons(&self.root, window, false);
        self.sync_font_ui_state(window);
        super::games::sync_media_player(self, window);
    }

    // -------------------------------------------------------------------------
    // Custom Sounds
    // -------------------------------------------------------------------------

    pub(super) fn toggle_custom_sound_set(&mut self, window: &YapfastWindow, on: bool) {
        self.layout.custom_sound_set = on;
        if on {
            self.custom_sounds = custom_sounds::CustomSoundStore::load_all(&self.root);
        } else {
            self.sound_preview = None;
            self.custom_sounds.clear();
        }
        self.sync_sound_overrides();
        window.set_custom_sound_set(on);
        window.set_custom_sounds(self.custom_sounds.rows(&self.root));
        window.set_custom_sound_error(SharedString::default());
        window.set_custom_sound_status(
            if on {
                super::i18n::tr("Custom sound set enabled.", "Свой набор звуков включён.")
            } else {
                super::i18n::tr(
                    "Custom sound set disabled; memory freed.",
                    "Свой набор звуков выключен; память освобождена.",
                )
            }
            .into(),
        );
        self.layout.write(&self.root);
    }

    pub(super) fn apply_picked_custom_sound(
        &mut self,
        window: &YapfastWindow,
        index: i32,
        picked: &std::path::Path,
    ) {
        let Some(&slot) = usize::try_from(index)
            .ok()
            .and_then(|i| custom_sounds::CustomSoundSlot::ALL.get(i))
        else {
            return;
        };
        match self
            .custom_sounds
            .import_file(&self.root, slot, picked, self.layout.custom_sound_set)
        {
            Ok(()) => {
                self.sync_sound_overrides();
                window.set_custom_sounds(self.custom_sounds.rows(&self.root));
                window.set_custom_sound_error(SharedString::default());
                window.set_custom_sound_status(
                    format!(
                        "{}: {}",
                        super::i18n::tr("Saved custom sound", "Сохранён звук"),
                        slot.label()
                    )
                    .into(),
                );
            }
            Err(err) => {
                window.set_custom_sound_status(SharedString::default());
                window.set_custom_sound_error(err.into());
            }
        }
    }

    pub(super) fn apply_picked_custom_sound_folder(
        &mut self,
        window: &YapfastWindow,
        dir: &std::path::Path,
    ) {
        match self
            .custom_sounds
            .import_folder(&self.root, dir, self.layout.custom_sound_set)
        {
            Ok((count, warnings)) => {
                self.sync_sound_overrides();
                window.set_custom_sounds(self.custom_sounds.rows(&self.root));
                if count == 0 {
                    window.set_custom_sound_status(SharedString::default());
                    window.set_custom_sound_error(
                        super::i18n::tr(
                            "No matching sound files found (name files like join.wav, leave.ogg, ring.mp3).",
                            "Подходящие звуковые файлы не найдены (используйте имена join.wav, leave.ogg, ring.mp3 и т.п.).",
                        )
                        .into(),
                    );
                } else {
                    window.set_custom_sound_status(
                        format!(
                            "{}: {count}",
                            super::i18n::tr("Imported sounds", "Импортировано звуков")
                        )
                        .into(),
                    );
                    if warnings.is_empty() {
                        window.set_custom_sound_error(SharedString::default());
                    } else {
                        window.set_custom_sound_error(warnings.join("; ").into());
                    }
                }
            }
            Err(err) => {
                window.set_custom_sound_status(SharedString::default());
                window.set_custom_sound_error(err.into());
            }
        }
    }

    pub(super) fn play_custom_sound_slot(&mut self, index: i32) {
        self.preview_sound_slot(index, false);
    }

    pub(super) fn preview_sound_slot(&mut self, index: i32, theme: bool) {
        if (theme && self.theme_editor.is_none()) || (!theme && !self.layout.custom_sound_set) {
            return;
        }
        self.sound_preview = None;
        let Some(&slot) = usize::try_from(index)
            .ok()
            .and_then(|i| custom_sounds::CustomSoundSlot::ALL.get(i))
        else {
            return;
        };
        let speaker = self.app.state.voice.speaker.as_deref();
        let pcm = theme
            .then(|| self.theme_sounds.get(slot))
            .flatten()
            .or_else(|| self.custom_sounds.get(slot));
        if let Some(ev) = slot.as_event() {
            let gain = self.layout.sound_gain(ev);
            let set = self.layout.sound_set;
            self.sound_preview = yapfast_core::sounds::preview(
                move || {
                    pcm.or_else(|| {
                        (set == yapfast_core::sounds::SoundSet::Discord)
                            .then(|| yapfast_core::sounds::load_discord_event_pcm(ev))
                            .flatten()
                    })
                    .unwrap_or_else(|| {
                        yapfast_core::sounds::render(set, ev)
                            .into_iter()
                            .map(|sample| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)
                            .collect()
                    })
                },
                gain,
                speaker,
            );
        } else {
            let gain = yapfast_core::sounds::gain(
                self.layout
                    .sound_volume
                    .unwrap_or(super::DEFAULT_SOUND_VOLUME),
            );
            self.sound_preview = match pcm {
                Some(pcm) => yapfast_core::sounds::preview(move || pcm, gain, speaker),
                #[cfg(feature = "discord")]
                None => {
                    use yapfast_core::ring::{self, Tone};
                    let tone = if slot == custom_sounds::CustomSoundSlot::Ring {
                        Tone::Incoming
                    } else {
                        Tone::Outgoing
                    };
                    ring::preview(tone, gain, speaker)
                }
                #[cfg(not(feature = "discord"))]
                None => None,
            };
        }
    }

    pub(super) fn reset_custom_sound_slot(&mut self, window: &YapfastWindow, index: i32) {
        let Some(&slot) = usize::try_from(index)
            .ok()
            .and_then(|i| custom_sounds::CustomSoundSlot::ALL.get(i))
        else {
            return;
        };
        self.custom_sounds.remove_slot(&self.root, slot);
        self.sync_sound_overrides();
        window.set_custom_sounds(self.custom_sounds.rows(&self.root));
        window.set_custom_sound_error(SharedString::default());
        window.set_custom_sound_status(
            format!(
                "{}: {}",
                super::i18n::tr("Reset sound slot", "Сброшен слот"),
                slot.label()
            )
            .into(),
        );
    }

    pub(super) fn reset_all_custom_sounds(&mut self, window: &YapfastWindow) {
        self.custom_sounds.remove_all(&self.root);
        self.sync_sound_overrides();
        window.set_custom_sounds(self.custom_sounds.rows(&self.root));
        window.set_custom_sound_error(SharedString::default());
        window.set_custom_sound_status(
            super::i18n::tr(
                "All custom sounds reset.",
                "Все пользовательские звуки сброшены.",
            )
            .into(),
        );
    }

    // -------------------------------------------------------------------------
    // App & Tray Icon Controls
    // -------------------------------------------------------------------------

    pub(super) fn choose_app_icon(&mut self, window: &YapfastWindow, mode: i32, theme_id: &str) {
        let Some(choice) = icon_choice_from_ui(mode, theme_id, &self.layout.app_icon) else {
            return;
        };
        self.layout.app_icon = choice;
        self.layout.write(&self.root);
        window.set_icon_error(SharedString::default());
        self.layout.apply_icons(&self.root, window, true);
    }

    pub(super) fn choose_tray_icon(&mut self, window: &YapfastWindow, mode: i32, theme_id: &str) {
        let Some(choice) = icon_choice_from_ui(mode, theme_id, &self.layout.tray_icon) else {
            return;
        };
        self.layout.tray_icon = choice;
        self.layout.write(&self.root);
        window.set_icon_error(SharedString::default());
        self.layout.apply_icons(&self.root, window, true);
    }

    pub(super) fn set_tray_uses_app_icon(&mut self, window: &YapfastWindow, same: bool) {
        self.layout.tray_uses_app_icon = Some(same);
        self.layout.write(&self.root);
        window.set_icon_error(SharedString::default());
        self.layout.apply_icons(&self.root, window, true);
    }

    pub(super) fn apply_picked_icon(
        &mut self,
        window: &YapfastWindow,
        tray: bool,
        picked: &std::path::Path,
    ) {
        let file_name = if tray { "tray.png" } else { "app.png" };
        let dest = self.root.join("icons").join(file_name);
        match crate::icon::import_custom_icon(picked, &dest) {
            Ok(_) => {
                let choice = crate::icon::IconChoice::Custom {
                    path: file_name.to_owned(),
                };
                if tray {
                    self.layout.tray_uses_app_icon = Some(false);
                    self.layout.tray_icon = choice;
                } else {
                    self.layout.app_icon = choice;
                }
                self.layout.write(&self.root);
                window.set_icon_error(SharedString::default());
                self.layout.apply_icons(&self.root, window, true);
            }
            Err(err) => {
                window.set_icon_error(err.into());
            }
        }
    }
}

/// What a new theme copied from another is called until the person names it.
fn copy_name(name: &str) -> String {
    format!("{name} {}", super::i18n::tr("copy", "копия"))
}

/// Drops the editor's models from the window, so they're held only while
/// it's open.
fn close_theme_editor(window: &YapfastWindow) {
    window.set_theme_editor(false);
    window.set_appearance_tab(0);
    window.set_theme_colours(ModelRc::default());
    window.set_theme_starts(ModelRc::default());
}

fn icon_choice_from_ui(
    mode: i32,
    theme_id: &str,
    current: &crate::icon::IconChoice,
) -> Option<crate::icon::IconChoice> {
    match mode {
        0 => Some(crate::icon::IconChoice::FollowTheme),
        1 => Some(crate::icon::IconChoice::Default),
        2 if !theme_id.is_empty() => Some(crate::icon::IconChoice::Theme {
            id: theme_id.to_owned(),
        }),
        3 => match current {
            crate::icon::IconChoice::Custom { .. } => Some(current.clone()),
            _ => None,
        },
        _ => None,
    }
}
