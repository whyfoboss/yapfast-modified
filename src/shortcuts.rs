//! Layout-independent built-in keyboard shortcuts matched by physical key
//! and exact modifier state, strictly subordinate to custom global keybinds
//! and focused text inputs.

use slint::winit_030::winit::keyboard::KeyCode;

use crate::zoom::Modifiers;

/// Message-browsing actions invoked by single keys while stepping through messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowseShortcut {
    Edit,
    Reply,
    Thread,
    Pin,
    Forward,
    Copy,
    Delete,
}

/// Built-in application shortcuts dispatched from [`resolve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortcutAction {
    ToggleShortcuts,
    CloseShortcuts,
    ToggleSettings,
    ToggleInbox,
    ToggleMute,
    ToggleDeafen,
    ToggleMembers,
    StepChannel(i32),
    StepServer(i32),
    MarkServerRead,
    MarkChannelRead,
    Browse(BrowseShortcut),
}

/// Current UI focus and overlay state controlling which built-in shortcuts are eligible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShortcutContext {
    pub workspace: bool,
    pub settings_open: bool,
    pub shortcuts_open: bool,
    pub modal_open: bool,
    pub leaving_link: bool,
    pub recording: bool,
    pub text_input_focused: bool,
    pub browsing: bool,
    pub voice_active: bool,
    pub has_room: bool,
    pub has_server: bool,
}

/// Resolves a physical key press + exact modifiers under `ctx`.
///
/// Custom global keybinds (`keybind.matched`) MUST be checked before calling this
/// function so custom bindings always take precedence over built-in shortcuts.
pub fn resolve(code: KeyCode, mods: Modifiers, ctx: &ShortcutContext) -> Option<ShortcutAction> {
    if !ctx.workspace || ctx.leaving_link || ctx.recording {
        return None;
    }

    let ctrl_only = mods.control && !mods.alt && !mods.shift && !mods.meta;
    let ctrl_shift = mods.control && mods.shift && !mods.alt && !mods.meta;
    let alt_only = mods.alt && !mods.control && !mods.shift && !mods.meta;
    let ctrl_alt = mods.control && mods.alt && !mods.shift && !mods.meta;
    let shift_only = mods.shift && !mods.control && !mods.alt && !mods.meta;
    let plain = !mods.control && !mods.alt && !mods.shift && !mods.meta;

    if ctx.shortcuts_open {
        return match code {
            KeyCode::Escape if plain => Some(ShortcutAction::CloseShortcuts),
            KeyCode::Slash if ctrl_only => Some(ShortcutAction::ToggleShortcuts),
            _ => None,
        };
    }

    // `Ctrl+/` opens the shortcuts sheet from the workspace or from Settings
    // (unless a text input is focused or another blocking modal is active).
    if code == KeyCode::Slash
        && ctrl_only
        && !ctx.text_input_focused
        && (ctx.settings_open || !ctx.modal_open)
    {
        return Some(ShortcutAction::ToggleShortcuts);
    }

    // `Ctrl+,` toggles Settings cleanly unless another blocking modal covers the window.
    if code == KeyCode::Comma && ctrl_only && (ctx.settings_open || !ctx.modal_open) {
        return Some(ShortcutAction::ToggleSettings);
    }

    if ctx.settings_open || ctx.modal_open {
        return None;
    }

    if code == KeyCode::KeyI && ctrl_only {
        return Some(ShortcutAction::ToggleInbox);
    }
    if code == KeyCode::KeyM && ctrl_shift && ctx.voice_active {
        return Some(ShortcutAction::ToggleMute);
    }
    if code == KeyCode::KeyD && ctrl_shift && ctx.voice_active {
        return Some(ShortcutAction::ToggleDeafen);
    }
    if code == KeyCode::KeyU && ctrl_shift {
        return Some(ShortcutAction::ToggleMembers);
    }
    if alt_only {
        match code {
            KeyCode::ArrowUp => return Some(ShortcutAction::StepChannel(-1)),
            KeyCode::ArrowDown => return Some(ShortcutAction::StepChannel(1)),
            _ => {}
        }
    }
    if ctrl_alt {
        match code {
            KeyCode::ArrowUp => return Some(ShortcutAction::StepServer(-1)),
            KeyCode::ArrowDown => return Some(ShortcutAction::StepServer(1)),
            _ => {}
        }
    }
    if code == KeyCode::Escape && shift_only && ctx.has_server {
        return Some(ShortcutAction::MarkServerRead);
    }

    // Focused text inputs own unmodified editing/typing/Escape keys.
    if ctx.text_input_focused {
        return None;
    }

    if plain {
        if ctx.browsing {
            return match code {
                KeyCode::KeyE => Some(ShortcutAction::Browse(BrowseShortcut::Edit)),
                KeyCode::KeyR => Some(ShortcutAction::Browse(BrowseShortcut::Reply)),
                KeyCode::KeyT => Some(ShortcutAction::Browse(BrowseShortcut::Thread)),
                KeyCode::KeyP => Some(ShortcutAction::Browse(BrowseShortcut::Pin)),
                KeyCode::KeyF => Some(ShortcutAction::Browse(BrowseShortcut::Forward)),
                KeyCode::KeyC => Some(ShortcutAction::Browse(BrowseShortcut::Copy)),
                KeyCode::Backspace | KeyCode::Delete => {
                    Some(ShortcutAction::Browse(BrowseShortcut::Delete))
                }
                _ => None,
            };
        }
        if code == KeyCode::Escape && ctx.has_room {
            return Some(ShortcutAction::MarkChannelRead);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_ctx() -> ShortcutContext {
        ShortcutContext {
            workspace: true,
            has_room: true,
            has_server: true,
            voice_active: true,
            ..Default::default()
        }
    }

    fn mods(control: bool, alt: bool, shift: bool, meta: bool) -> Modifiers {
        Modifiers {
            control,
            alt,
            shift,
            meta,
        }
    }

    #[test]
    fn resolves_layout_independent_physical_keys_with_exact_modifiers() {
        let ctx = workspace_ctx();
        let ctrl = mods(true, false, false, false);
        let ctrl_shift = mods(true, false, true, false);
        let alt = mods(false, true, false, false);
        let ctrl_alt = mods(true, true, false, false);
        let shift = mods(false, false, true, false);

        // Russian layout produces `.` on KeyCode::Slash, `Ь` on KeyCode::KeyM, etc.
        assert_eq!(
            resolve(KeyCode::Slash, ctrl, &ctx),
            Some(ShortcutAction::ToggleShortcuts)
        );
        assert_eq!(
            resolve(KeyCode::Comma, ctrl, &ctx),
            Some(ShortcutAction::ToggleSettings)
        );
        assert_eq!(
            resolve(KeyCode::KeyI, ctrl, &ctx),
            Some(ShortcutAction::ToggleInbox)
        );
        assert_eq!(
            resolve(KeyCode::KeyM, ctrl_shift, &ctx),
            Some(ShortcutAction::ToggleMute)
        );
        assert_eq!(
            resolve(KeyCode::KeyD, ctrl_shift, &ctx),
            Some(ShortcutAction::ToggleDeafen)
        );
        assert_eq!(
            resolve(KeyCode::KeyU, ctrl_shift, &ctx),
            Some(ShortcutAction::ToggleMembers)
        );
        assert_eq!(
            resolve(KeyCode::ArrowUp, alt, &ctx),
            Some(ShortcutAction::StepChannel(-1))
        );
        assert_eq!(
            resolve(KeyCode::ArrowDown, alt, &ctx),
            Some(ShortcutAction::StepChannel(1))
        );
        assert_eq!(
            resolve(KeyCode::ArrowUp, ctrl_alt, &ctx),
            Some(ShortcutAction::StepServer(-1))
        );
        assert_eq!(
            resolve(KeyCode::ArrowDown, ctrl_alt, &ctx),
            Some(ShortcutAction::StepServer(1))
        );
        assert_eq!(
            resolve(KeyCode::Escape, shift, &ctx),
            Some(ShortcutAction::MarkServerRead)
        );

        // Extra modifiers must not accidentally trigger simpler chords.
        assert_eq!(resolve(KeyCode::Slash, ctrl_alt, &ctx), None);
        assert_eq!(
            resolve(KeyCode::Slash, mods(true, false, false, true), &ctx),
            None
        );
        assert_eq!(resolve(KeyCode::KeyM, ctrl, &ctx), None);
    }

    #[test]
    fn focused_text_input_beats_plain_and_browsing_shortcuts() {
        let mut ctx = workspace_ctx();
        ctx.text_input_focused = true;
        ctx.browsing = true;
        let plain = Modifiers::default();

        assert_eq!(resolve(KeyCode::KeyE, plain, &ctx), None);
        assert_eq!(resolve(KeyCode::Escape, plain, &ctx), None);
        assert_eq!(resolve(KeyCode::Backspace, plain, &ctx), None);
        assert_eq!(
            resolve(KeyCode::KeyC, mods(true, false, false, false), &ctx),
            None
        );

        // Once unfocused, browsing and Escape mark-read apply.
        ctx.text_input_focused = false;
        assert_eq!(
            resolve(KeyCode::KeyE, plain, &ctx),
            Some(ShortcutAction::Browse(BrowseShortcut::Edit))
        );
        assert_eq!(
            resolve(KeyCode::Delete, plain, &ctx),
            Some(ShortcutAction::Browse(BrowseShortcut::Delete))
        );
        ctx.browsing = false;
        assert_eq!(
            resolve(KeyCode::Escape, plain, &ctx),
            Some(ShortcutAction::MarkChannelRead)
        );
    }

    #[test]
    fn shortcuts_overlay_closes_on_escape_or_ctrl_slash_only() {
        let mut ctx = workspace_ctx();
        ctx.shortcuts_open = true;
        assert_eq!(
            resolve(KeyCode::Escape, Modifiers::default(), &ctx),
            Some(ShortcutAction::CloseShortcuts)
        );
        assert_eq!(
            resolve(KeyCode::Slash, mods(true, false, false, false), &ctx),
            Some(ShortcutAction::ToggleShortcuts)
        );
        assert_eq!(
            resolve(KeyCode::Comma, mods(true, false, false, false), &ctx),
            None
        );
        assert_eq!(
            resolve(KeyCode::KeyI, mods(true, false, false, false), &ctx),
            None
        );
    }

    #[test]
    fn ctrl_slash_works_in_settings_but_yields_to_text_input_and_recording() {
        let ctrl = mods(true, false, false, false);
        let mut ctx = workspace_ctx();
        ctx.settings_open = true;
        ctx.modal_open = true;
        assert_eq!(
            resolve(KeyCode::Slash, ctrl, &ctx),
            Some(ShortcutAction::ToggleShortcuts)
        );

        ctx.text_input_focused = true;
        assert_eq!(resolve(KeyCode::Slash, ctrl, &ctx), None);

        ctx.text_input_focused = false;
        ctx.recording = true;
        assert_eq!(resolve(KeyCode::Slash, ctrl, &ctx), None);
        assert_eq!(resolve(KeyCode::Comma, ctrl, &ctx), None);
    }
}
