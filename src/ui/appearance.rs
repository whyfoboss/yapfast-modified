//! Appearance: choosing a theme, and making and editing the person's own.

use super::*;

impl Adapter {
    /// Chooses a custom visual/layout UI theme (`Default`, `Dark+`, etc.),
    /// applying its geometry tokens and signature default palette.
    pub(super) fn choose_ui_theme(&mut self, window: &YapfastWindow, id: &str) -> bool {
        let Some(ui) = theme::find_ui_theme(id) else {
            return false;
        };
        self.cancel_nav_transition(window);
        let compact_cards_changed =
            (self.layout.ui_theme.as_deref() == Some("dark-plus")) != (ui.id == "dark-plus");
        self.layout.ui_theme = Some(ui.id.to_owned());
        self.restyle |= compact_cards_changed;
        window.set_ui_theme_id(ui.id.into());
        ui.style.apply(window);
        let palette_id = if ui.id == theme::UI_THEMES[0].id {
            if window.global::<yapfast_ui::ClientStyle>().get_enabled() {
                "bonfire"
            } else {
                "yap"
            }
        } else {
            ui.default_palette
        };
        let (chosen_id, chosen) = {
            let (id, chosen) = theme::chosen(Some(palette_id), &self.layout.custom_themes);
            (id.to_owned(), theme::adapt_for_ui(Some(ui.id), id, chosen))
        };
        window.set_theme_id(chosen_id.as_str().into());
        self.set_theme(window, &chosen);
        if compact_cards_changed && self.restyle {
            self.refresh(window);
        }
        crate::icon::apply_theme(window, chosen.accent, chosen.on_accent);
        self.layout.theme = Some(chosen_id);
        self.layout.write(&self.root);
        super::games::sync_media_player(self, window);
        true
    }

    /// Shows the window in a colour palette, built in or the person's own,
    /// keeping whichever custom UI theme is active. False for an unknown id.
    pub(super) fn choose_theme(&mut self, window: &YapfastWindow, id: &str) -> bool {
        let Some((id, chosen)) =
            theme::lookup(id, &self.layout.custom_themes).map(|(id, theme)| (id.to_owned(), theme))
        else {
            return false;
        };
        let chosen = theme::adapt_for_ui(self.layout.ui_theme.as_deref(), &id, chosen);
        self.cancel_nav_transition(window);
        window.set_theme_id(id.as_str().into());
        theme::ui_style(self.layout.ui_theme.as_deref()).apply(window);
        self.set_theme(window, &chosen);
        crate::icon::apply_theme(window, chosen.accent, chosen.on_accent);
        self.layout.theme = Some(id);
        self.layout.write(&self.root);
        true
    }

    /// Shows the window in another theme's colours, building again what
    /// carries the old mention colour in its markup: message rows, the
    /// topic, pins and search results.
    pub(super) fn set_theme(&mut self, window: &YapfastWindow, theme: &theme::Theme) {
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

    /// Opens the editor on a copy of the theme shown, which the person can
    /// swap for any other.
    pub(super) fn new_theme(&mut self, window: &YapfastWindow) {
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
        self.open_theme_editor(window, theme::Editor::new(None, base, start));
    }

    /// Opens the editor on one of the person's own themes.
    pub(super) fn edit_theme(&mut self, window: &YapfastWindow, id: &str) {
        let Some(custom) = self
            .layout
            .custom_themes
            .iter()
            .find(|custom| custom.id == id)
        else {
            return;
        };
        window.set_theme_name(custom.name.as_str().into());
        let editor = theme::Editor::new(Some(custom.id.clone()), custom.base, custom.theme);
        self.open_theme_editor(window, editor);
    }

    fn open_theme_editor(&mut self, window: &YapfastWindow, editor: theme::Editor) {
        window.set_theme_editing_saved(editor.editing.is_some());
        window.set_theme_dark(editor.theme.dark);
        window.set_theme_colours(editor.rows());
        window.set_theme_can_save(true);
        window.set_theme_editor(true);
        self.set_theme(window, &editor.theme);
        self.theme_editor = Some(editor);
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
        self.set_theme(window, &theme);
        if (theme.accent, theme.on_accent) != prev_icons {
            crate::icon::preview_theme(window, theme.accent, theme.on_accent);
        }
    }

    /// A colour's field changed: the window shows it at once if it's a
    /// colour.
    pub(super) fn theme_colour_edited(&mut self, window: &YapfastWindow, index: i32, text: &str) {
        let Some(editor) = self.theme_editor.as_mut() else {
            return;
        };
        let prev_icons = (editor.theme.accent, editor.theme.on_accent);
        let changed = usize::try_from(index).is_ok_and(|index| editor.edit(index, text));
        window.set_theme_can_save(editor.valid());
        if changed {
            let theme = editor.theme;
            self.set_theme(window, &theme);
            if (theme.accent, theme.on_accent) != prev_icons {
                crate::icon::preview_theme(window, theme.accent, theme.on_accent);
            }
        }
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
        let custom = &mut self.layout.custom_themes;
        let saved = editor
            .editing
            .as_ref()
            .and_then(|id| custom.iter_mut().find(|custom| custom.id == *id));
        let id = match saved {
            Some(saved) => {
                saved.name = name;
                saved.theme = editor.theme;
                saved.id.clone()
            }
            None => {
                let id = theme::new_id(custom);
                custom.push(theme::Custom {
                    id: id.clone(),
                    name,
                    base: editor.base,
                    theme: editor.theme,
                });
                id
            }
        };
        close_theme_editor(window);
        window.set_themes(theme::cards(&self.layout.custom_themes));
        self.choose_theme(window, &id);
    }

    /// Closes the editor and shows the theme from before it opened.
    pub(super) fn cancel_theme(&mut self, window: &YapfastWindow) {
        if self.theme_editor.take().is_some() {
            close_theme_editor(window);
            let (id, before) =
                theme::chosen(self.layout.theme.as_deref(), &self.layout.custom_themes);
            let before = theme::adapt_for_ui(self.layout.ui_theme.as_deref(), id, before);
            theme::ui_style(self.layout.ui_theme.as_deref()).apply(window);
            self.set_theme(window, &before);
            crate::icon::preview_theme(window, before.accent, before.on_accent);
        }
    }

    /// Deletes the theme being edited. If it was the chosen one, Yap shows.
    pub(super) fn delete_theme(&mut self, window: &YapfastWindow) {
        let Some(editor) = self.theme_editor.take() else {
            return;
        };
        close_theme_editor(window);
        if let Some(id) = editor.editing {
            self.layout.custom_themes.retain(|custom| custom.id != id);
        }
        window.set_themes(theme::cards(&self.layout.custom_themes));
        let (id, _) = theme::chosen(self.layout.theme.as_deref(), &self.layout.custom_themes);
        let id = id.to_owned();
        self.choose_theme(window, &id);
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
    window.set_theme_colours(ModelRc::default());
    window.set_theme_starts(ModelRc::default());
}
