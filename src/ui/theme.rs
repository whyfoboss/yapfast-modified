//! The window's colours: a full set of what `Theme` in `ui/theme.slint` holds,
//! which Yapfast sets on the window to change them all at once.

use std::{cell::Cell, rc::Rc};

use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};
use yapfast_ui::YapfastWindow;

/// Opaque `#rrggbb`.
const fn rgb(hex: u32) -> Color {
    Color::from_argb_encoded(0xff00_0000 | hex)
}

/// `#rrggbbaa`, as Slint writes a colour with alpha.
const fn rgba(hex: u32) -> Color {
    Color::from_argb_encoded(hex.rotate_right(8))
}

/// Declares `Theme` with one field per colour of the Slint global, and the
/// window's getter and setter for each.
macro_rules! theme {
    ($($name:ident ($get:ident, $set:ident),)*) => {
        /// A full set of the window's colours, and whether they make a dark
        /// theme. `ui/theme.slint` describes each.
        #[derive(Clone, Copy, Debug, PartialEq)]
        pub struct Theme {
            pub dark: bool,
            $(pub $name: Color,)*
        }

        impl Theme {
            /// Sets only the colours that differ from those the window
            /// shows: nothing when it starts in Yap, its defaults.
            fn set(&self, tokens: &yapfast_ui::Theme<'_>) {
                if tokens.get_dark() != self.dark {
                    tokens.set_dark(self.dark);
                }
                $(if tokens.$get() != self.$name {
                    tokens.$set(self.$name);
                })*
            }

            /// Each colour's name, as `ui/theme.slint` has it but with `_`
            /// for `-`, in the order of [`Self::colour`].
            pub const NAMES: &[&str] = &[$(stringify!($name),)*];

            pub fn colour(&self, index: usize) -> Option<Color> {
                [$(self.$name,)*].get(index).copied()
            }

            pub fn colour_mut(&mut self, index: usize) -> Option<&mut Color> {
                [$(&mut self.$name,)*].into_iter().nth(index)
            }

            /// The colours the window shows now.
            #[cfg(test)]
            pub fn shown(window: &YapfastWindow) -> Self {
                let tokens = window.global::<yapfast_ui::Theme>();
                Self { dark: tokens.get_dark(), $($name: tokens.$get(),)* }
            }
        }
    };
}

theme! {
    rail(get_rail, set_rail),
    sidebar(get_sidebar, set_sidebar),
    panel(get_panel, set_panel),
    chat(get_chat, set_chat),
    stage(get_stage, set_stage),
    raised(get_raised, set_raised),
    field(get_field, set_field),
    sunken(get_sunken, set_sunken),
    hover(get_hover, set_hover),
    active(get_active, set_active),
    row_hover(get_row_hover, set_row_hover),
    line(get_line, set_line),
    edge(get_edge, set_edge),
    outline(get_outline, set_outline),
    outline_chat(get_outline_chat, set_outline_chat),
    outline_field(get_outline_field, set_outline_field),
    text(get_text, set_text),
    secondary(get_secondary, set_secondary),
    muted(get_muted, set_muted),
    faint(get_faint, set_faint),
    accent(get_accent, set_accent),
    accent_hover(get_accent_hover, set_accent_hover),
    on_accent(get_on_accent, set_on_accent),
    accent_soft(get_accent_soft, set_accent_soft),
    mentioned(get_mentioned, set_mentioned),
    mentioned_hover(get_mentioned_hover, set_mentioned_hover),
    danger(get_danger, set_danger),
    danger_hover(get_danger_hover, set_danger_hover),
    on_danger(get_on_danger, set_on_danger),
    live(get_live, set_live),
    loud(get_loud, set_loud),
    link(get_link, set_link),
    button_default(get_button_default, set_button_default),
    button_default_hover(get_button_default_hover, set_button_default_hover),
    overlay(get_overlay, set_overlay),
    shimmer(get_shimmer, set_shimmer),
    reply_spine(get_reply_spine, set_reply_spine),
    tooltip(get_tooltip, set_tooltip),
    avatar(get_avatar, set_avatar),
}

/// Yapfast's own colours: layered graphite with a marigold accent. The defaults
/// in `ui/theme.slint` are these, so the first frame shows them.
pub const YAP: Theme = Theme {
    dark: true,
    rail: rgb(0x111215),
    sidebar: rgb(0x17181c),
    panel: rgb(0x121316),
    chat: rgb(0x1e1f24),
    stage: rgb(0x1e1f24),
    raised: rgb(0x26272e),
    field: rgb(0x2a2b32),
    sunken: rgb(0x0e0f12),
    hover: rgb(0x222329),
    active: rgb(0x2c2d35),
    row_hover: rgb(0x1a1b20),
    line: rgb(0x2c2d34),
    outline: rgb(0x2c2d34),
    outline_chat: rgb(0x2c2d34),
    outline_field: rgb(0x2c2d34),
    edge: rgb(0x0c0d0f),
    text: rgb(0xeef0f4),
    secondary: rgb(0xb5b8c1),
    muted: rgb(0x8d919c),
    faint: rgb(0x5c606a),
    accent: rgb(0xffbf47),
    accent_hover: rgb(0xffcd70),
    on_accent: rgb(0x1d1607),
    accent_soft: rgba(0xffbf4726),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x3ecf7e),
    loud: rgb(0xff8c42),
    link: rgb(0x64adf6),
    button_default: rgb(0x33343c),
    button_default_hover: rgb(0x3c3d46),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x4a4c56),
    tooltip: rgb(0x0b0c0e),
    avatar: rgb(0x6b7280),
};

/// Black and white, in Discord's Onyx family: pure black grounds with raised
/// greys, white text and a white accent. Colour is kept only where it carries
/// meaning: presence dots, danger, live voice, mention and unread badges, and
/// the role colours servers set.
const ONYX: Theme = Theme {
    dark: true,
    rail: rgb(0x000000),
    sidebar: rgb(0x0a0a0a),
    panel: rgb(0x0a0a0a),
    chat: rgb(0x000000),
    stage: rgb(0x000000),
    raised: rgb(0x111111),
    field: rgb(0x0a0a0a),
    sunken: rgb(0x000000),
    hover: rgb(0x1a1a1a),
    active: rgb(0x1a1a1a),
    row_hover: rgb(0x0a0a0a),
    line: rgb(0x2a2a2a),
    outline: rgb(0x2a2a2a),
    outline_chat: rgb(0x2a2a2a),
    outline_field: rgb(0x2a2a2a),
    edge: rgb(0x000000),
    text: rgb(0xffffff),
    secondary: rgb(0xa0a0a0),
    muted: rgb(0x8a8a8a),
    faint: rgb(0x666666),
    accent: rgb(0xffffff),
    accent_hover: rgb(0xd9d9d9),
    on_accent: rgb(0x000000),
    accent_soft: rgba(0xffffff1f),
    mentioned: rgba(0xffffff12),
    mentioned_hover: rgba(0xffffff1f),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x23a55a),
    loud: rgb(0xe64f53),
    link: rgb(0xcfcfcf),
    button_default: rgb(0x1a1a1a),
    button_default_hover: rgb(0x262626),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x2a2a2a),
    tooltip: rgb(0x0a0a0a),
    avatar: rgb(0x555555),
};

/// Discord's own dark theme (Dark, `.theme-dark` with `.theme-darker` in its
/// web client's CSS) on Yapfast's surfaces, with blurple for the accent.
const BONFIRE: Theme = Theme {
    dark: true,
    rail: rgb(0x121214),
    sidebar: rgb(0x121214),
    panel: rgb(0x202024),
    chat: rgb(0x1a1a1e),
    stage: rgb(0x1a1a1e),
    raised: rgb(0x242429),
    field: rgb(0x202024),
    sunken: rgb(0x121214),
    hover: rgb(0x222225),
    active: rgb(0x2d2d30),
    row_hover: rgb(0x242428),
    line: rgb(0x38383f),
    outline: rgb(0x222225),
    outline_chat: rgb(0x29292d),
    outline_field: rgb(0x27282b),
    edge: rgb(0x303036),
    text: rgb(0xefeff1),
    secondary: rgb(0xabacb2),
    muted: rgb(0x96979e),
    faint: rgb(0x6c6f7c),
    accent: rgb(0x5865f2),
    accent_hover: rgb(0x4452bb),
    on_accent: rgb(0xffffff),
    accent_soft: rgba(0x5865f226),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xd22d39),
    danger_hover: rgb(0xa9232e),
    on_danger: rgb(0xffffff),
    live: rgb(0x23a55a),
    loud: rgb(0xf0b232),
    link: rgb(0x4d96ee),
    button_default: rgb(0x323237),
    button_default_hover: rgb(0x36363c),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x474851),
    tooltip: rgb(0x242429),
    avatar: rgb(0x5c5e66),
};

/// Catppuccin's darkest flavour, with mauve for the accent.
const CATPPUCCIN_MOCHA: Theme = Theme {
    dark: true,
    rail: rgb(0x11111b),
    sidebar: rgb(0x181825),
    panel: rgb(0x11111b),
    chat: rgb(0x1e1e2e),
    stage: rgb(0x1e1e2e),
    raised: rgb(0x313244),
    field: rgb(0x313244),
    sunken: rgb(0x11111b),
    hover: rgb(0x282839),
    active: rgb(0x45475a),
    row_hover: rgb(0x1a1a29),
    line: rgb(0x313244),
    outline: rgb(0x313244),
    outline_chat: rgb(0x313244),
    outline_field: rgb(0x313244),
    edge: rgb(0x11111b),
    text: rgb(0xcdd6f4),
    secondary: rgb(0xbac2de),
    muted: rgb(0x9399b2),
    faint: rgb(0x6c7086),
    accent: rgb(0xcba6f7),
    accent_hover: rgb(0xccb4f6),
    on_accent: rgb(0x11111b),
    accent_soft: rgba(0xcba6f726),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0xa6e3a1),
    loud: rgb(0xfab387),
    link: rgb(0x89b4fa),
    button_default: rgb(0x45475a),
    button_default_hover: rgb(0x585b70),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x585b70),
    tooltip: rgb(0x11111b),
    avatar: rgb(0x6c7086),
};

/// Catppuccin's light flavour, with mauve for the accent.
const CATPPUCCIN_LATTE: Theme = Theme {
    dark: false,
    rail: rgb(0xdce0e8),
    sidebar: rgb(0xe6e9ef),
    panel: rgb(0xdce0e8),
    chat: rgb(0xeff1f5),
    stage: rgb(0xeff1f5),
    raised: rgb(0xe6e9ef),
    field: rgb(0xdce0e8),
    sunken: rgb(0xdce0e8),
    hover: rgb(0xe0e4eb),
    active: rgb(0xccd0da),
    row_hover: rgb(0xeaedf2),
    line: rgb(0xccd0da),
    outline: rgb(0xccd0da),
    outline_chat: rgb(0xccd0da),
    outline_field: rgb(0xccd0da),
    edge: rgb(0xbcc0cc),
    text: rgb(0x4c4f69),
    secondary: rgb(0x5c5f77),
    muted: rgb(0x7c7f93),
    faint: rgb(0x8c8fa1),
    accent: rgb(0x8839ef),
    accent_hover: rgb(0x793ece),
    on_accent: rgb(0xeff1f5),
    accent_soft: rgba(0x8839ef26),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xd20f39),
    danger_hover: rgb(0xb01f45),
    on_danger: rgb(0xffffff),
    live: rgb(0x40a02b),
    loud: rgb(0xfe640b),
    link: rgb(0x1e66f5),
    button_default: rgb(0xccd0da),
    button_default_hover: rgb(0xbcc0cc),
    overlay: rgb(0x000000),
    shimmer: rgba(0xffffff80),
    reply_spine: rgb(0xacb0be),
    tooltip: rgb(0xeff1f5),
    avatar: rgb(0x7c7f93),
};

/// Dracula, with purple for the accent.
const DRACULA: Theme = Theme {
    dark: true,
    rail: rgb(0x191a21),
    sidebar: rgb(0x21222c),
    panel: rgb(0x191a21),
    chat: rgb(0x282a36),
    stage: rgb(0x282a36),
    raised: rgb(0x343746),
    field: rgb(0x343746),
    sunken: rgb(0x191a21),
    hover: rgb(0x2e303e),
    active: rgb(0x44475a),
    row_hover: rgb(0x242631),
    line: rgb(0x343746),
    outline: rgb(0x343746),
    outline_chat: rgb(0x343746),
    outline_field: rgb(0x343746),
    edge: rgb(0x191a21),
    text: rgb(0xf8f8f2),
    secondary: rgb(0xcbd0db),
    muted: rgb(0x9ea8c3),
    faint: rgb(0x6272a4),
    accent: rgb(0xbd93f9),
    accent_hover: rgb(0xccacf7),
    on_accent: rgb(0x191a21),
    accent_soft: rgba(0xbd93f926),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x50fa7b),
    loud: rgb(0xffb86c),
    link: rgb(0x8be9fd),
    button_default: rgb(0x44475a),
    button_default_hover: rgb(0x4e5674),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x44475a),
    tooltip: rgb(0x191a21),
    avatar: rgb(0x6272a4),
};

/// Nord's Polar Night and Snow Storm, with frost for the accent. Polar
/// Night has no shade below nord0, so the rail and sidebar darken it.
const NORD: Theme = Theme {
    dark: true,
    rail: rgb(0x242932),
    sidebar: rgb(0x292e39),
    panel: rgb(0x242932),
    chat: rgb(0x2e3440),
    stage: rgb(0x2e3440),
    raised: rgb(0x3b4252),
    field: rgb(0x3b4252),
    sunken: rgb(0x21252e),
    hover: rgb(0x343b49),
    active: rgb(0x434c5e),
    row_hover: rgb(0x2b313c),
    line: rgb(0x3b4252),
    outline: rgb(0x3b4252),
    outline_chat: rgb(0x3b4252),
    outline_field: rgb(0x3b4252),
    edge: rgb(0x1f232c),
    text: rgb(0xeceff4),
    secondary: rgb(0xd8dee9),
    muted: rgb(0x99a1b0),
    faint: rgb(0x616e88),
    accent: rgb(0x88c0d0),
    accent_hover: rgb(0xa6cedb),
    on_accent: rgb(0x2e3440),
    accent_soft: rgba(0x88c0d026),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xd83238),
    danger_hover: rgb(0xba272d),
    on_danger: rgb(0xffffff),
    live: rgb(0xa3be8c),
    loud: rgb(0xd08770),
    link: rgb(0x81a1c1),
    button_default: rgb(0x434c5e),
    button_default_hover: rgb(0x4c566a),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x4c566a),
    tooltip: rgb(0x1f232c),
    avatar: rgb(0x616e88),
};

/// Gruvbox's dark palette at medium contrast, with orange for the accent.
const GRUVBOX_DARK: Theme = Theme {
    dark: true,
    rail: rgb(0x1d2021),
    sidebar: rgb(0x222424),
    panel: rgb(0x1d2021),
    chat: rgb(0x282828),
    stage: rgb(0x282828),
    raised: rgb(0x3c3836),
    field: rgb(0x32302f),
    sunken: rgb(0x171a1a),
    hover: rgb(0x32302f),
    active: rgb(0x504945),
    row_hover: rgb(0x222424),
    line: rgb(0x3c3836),
    outline: rgb(0x3c3836),
    outline_chat: rgb(0x3c3836),
    outline_field: rgb(0x3c3836),
    edge: rgb(0x141617),
    text: rgb(0xebdbb2),
    secondary: rgb(0xd5c4a1),
    muted: rgb(0xa89984),
    faint: rgb(0x7c6f64),
    accent: rgb(0xfe8019),
    accent_hover: rgb(0xfc9822),
    on_accent: rgb(0x1d2021),
    accent_soft: rgba(0xfe801926),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0xb8bb26),
    loud: rgb(0xfabd2f),
    link: rgb(0x83a598),
    button_default: rgb(0x504945),
    button_default_hover: rgb(0x665c54),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x665c54),
    tooltip: rgb(0x141617),
    avatar: rgb(0x7c6f64),
};

/// Tokyo Night, the Night style, with blue for the accent.
const TOKYO_NIGHT: Theme = Theme {
    dark: true,
    rail: rgb(0x13131a),
    sidebar: rgb(0x16161e),
    panel: rgb(0x13131a),
    chat: rgb(0x1a1b26),
    stage: rgb(0x1a1b26),
    raised: rgb(0x1f2335),
    field: rgb(0x1f2335),
    sunken: rgb(0x121218),
    hover: rgb(0x1c1f2e),
    active: rgb(0x292e42),
    row_hover: rgb(0x181822),
    line: rgb(0x292e42),
    outline: rgb(0x292e42),
    outline_chat: rgb(0x292e42),
    outline_field: rgb(0x292e42),
    edge: rgb(0x0f0f15),
    text: rgb(0xc0caf5),
    secondary: rgb(0xa9b1d6),
    muted: rgb(0x737aa2),
    faint: rgb(0x545c7e),
    accent: rgb(0x7aa2f7),
    accent_hover: rgb(0x80bafa),
    on_accent: rgb(0x16161e),
    accent_soft: rgba(0x7aa2f726),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x9ece6a),
    loud: rgb(0xff9e64),
    link: rgb(0x7dcfff),
    button_default: rgb(0x292e42),
    button_default_hover: rgb(0x3b4261),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x3b4261),
    tooltip: rgb(0x0f0f15),
    avatar: rgb(0x565f89),
};

/// Rosé Pine's light variant, with rose for the accent.
const ROSE_PINE_DAWN: Theme = Theme {
    dark: false,
    rail: rgb(0xdfdad9),
    sidebar: rgb(0xf2e9e1),
    panel: rgb(0xdfdad9),
    chat: rgb(0xfaf4ed),
    stage: rgb(0xfaf4ed),
    raised: rgb(0xfffaf3),
    field: rgb(0xf2e9e1),
    sunken: rgb(0xf4ede8),
    hover: rgb(0xeae3de),
    active: rgb(0xdfdad9),
    row_hover: rgb(0xf4ede8),
    line: rgb(0xdfdad9),
    outline: rgb(0xdfdad9),
    outline_chat: rgb(0xdfdad9),
    outline_field: rgb(0xdfdad9),
    edge: rgb(0xcecacd),
    text: rgb(0x575279),
    secondary: rgb(0x797593),
    muted: rgb(0x87829b),
    faint: rgb(0x9893a5),
    accent: rgb(0xd7827e),
    accent_hover: rgb(0xc9767c),
    on_accent: rgb(0x39354f),
    accent_soft: rgba(0xd7827e2e),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xd22d39),
    danger_hover: rgb(0xb0232e),
    on_danger: rgb(0xffffff),
    live: rgb(0x56949f),
    loud: rgb(0xea9d34),
    link: rgb(0x286983),
    button_default: rgb(0xdfdad9),
    button_default_hover: rgb(0xcecacd),
    overlay: rgb(0x575279),
    shimmer: rgba(0xffffff99),
    reply_spine: rgb(0xcecacd),
    tooltip: rgb(0xfffaf3),
    avatar: rgb(0x9893a5),
};

/// Yapfast's own: cherry blossom on rice paper, pink on a pale pink ground.
const SAKURA: Theme = Theme {
    dark: false,
    rail: rgb(0xf6dbe5),
    sidebar: rgb(0xfcecf2),
    panel: rgb(0xf6dbe5),
    chat: rgb(0xfff8fb),
    stage: rgb(0xfff8fb),
    raised: rgb(0xfbe9f0),
    field: rgb(0xfbe5ee),
    sunken: rgb(0xf8e1ea),
    hover: rgb(0xf8e2eb),
    active: rgb(0xf2d1de),
    row_hover: rgb(0xfdf1f6),
    line: rgb(0xf2d6e1),
    outline: rgb(0xf2d6e1),
    outline_chat: rgb(0xf2d6e1),
    outline_field: rgb(0xf2d6e1),
    edge: rgb(0xe9c6d3),
    text: rgb(0x4a3541),
    secondary: rgb(0x6d5361),
    muted: rgb(0x957685),
    faint: rgb(0xa8899a),
    accent: rgb(0xd5588a),
    accent_hover: rgb(0xc44a7b),
    on_accent: rgb(0xffffff),
    accent_soft: rgba(0xd5588a24),
    mentioned: rgba(0xf8a5001f),
    mentioned_hover: rgba(0xf8a50029),
    danger: rgb(0xd2404f),
    danger_hover: rgb(0xbd3242),
    on_danger: rgb(0xffffff),
    live: rgb(0x2f9e6e),
    loud: rgb(0xee8a45),
    link: rgb(0x6a5ad0),
    button_default: rgb(0xf4d6e1),
    button_default_hover: rgb(0xedc6d4),
    overlay: rgb(0x6b2d4a),
    shimmer: rgba(0xffffffa0),
    reply_spine: rgb(0xe2bccb),
    tooltip: rgb(0xffffff),
    avatar: rgb(0xc08aa2),
};

/// Scalar layout geometry and visual chrome tokens applied via `ThemeStyle`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub font_family: &'static str,
    pub panel_radius: f32,
    pub card_radius: f32,
    pub button_radius: f32,
    pub input_radius: f32,
    pub panel_gap: f32,
    pub window_pad: f32,
    pub border_width: f32,
    pub panel_border_width: f32,
    pub rail_radius: f32,
    pub server_tile_radius: f32,
    pub avatar_radius_ratio: f32,
    pub activity_radius: f32,
    /// `0` Standard, `1` IDE bordered, `2` Pill, `3` Wireframe, `4` Ghost, `5` Fluent.
    pub button_style: i32,
    /// `0` Fill, `1` Left bar, `2` Pill, `3` Bracket/terminal.
    pub nav_indicator_style: i32,
    pub show_dividers: bool,
    pub compact_density: bool,
    pub flat_surfaces: bool,
    pub tooltip_radius: f32,
    pub badge_tip_radius: f32,
    pub header_style: i32,
    pub composer_style: i32,
    pub toggle_style: i32,
    pub message_inset: f32,
    pub message_group_gap: f32,
    pub message_cards: bool,
    pub mac_window_controls: bool,
    pub spotify_dock: bool,
    pub midnight_player: bool,
    pub server_accent_ring: bool,
    pub server_tile_border: bool,
    pub fluent_elevation: bool,
    pub accent_headings: bool,
    pub github_headers: bool,
    pub message_dividers: bool,
    pub flat_monolith: bool,
    pub footer_height: f32,
    pub footer_pad: f32,
    pub rail_full_height: bool,
    pub night_chrome: bool,
    pub scrollbar_width: f32,
    pub subtle_control_borders: bool,
    pub default_folder_color: Color,
    pub folder_surface: Color,
    pub inset_composer: bool,
    pub separate_chat_header: bool,
    pub header_height: f32,
    pub full_width_header: bool,
    pub tui_chrome: bool,
    pub rail_cards: bool,
    pub square_scrollbars: bool,
    pub focus_only_input_borders: bool,
}

impl Style {
    pub const DEFAULT: Self = Self {
        font_family: "",
        panel_radius: 0.0,
        card_radius: 12.0,
        button_radius: 6.0,
        input_radius: 10.0,
        panel_gap: 0.0,
        window_pad: 0.0,
        border_width: 1.0,
        panel_border_width: 0.0,
        rail_radius: 0.0,
        server_tile_radius: 14.0,
        avatar_radius_ratio: 0.5,
        activity_radius: 10.0,
        button_style: 0,
        nav_indicator_style: 0,
        show_dividers: true,
        compact_density: false,
        flat_surfaces: false,
        tooltip_radius: 6.0,
        badge_tip_radius: 8.0,
        header_style: 0,
        composer_style: 0,
        toggle_style: 0,
        message_inset: 0.0,
        message_group_gap: 0.0,
        message_cards: false,
        mac_window_controls: false,
        spotify_dock: false,
        midnight_player: false,
        server_accent_ring: false,
        server_tile_border: false,
        fluent_elevation: false,
        accent_headings: false,
        github_headers: false,
        message_dividers: false,
        flat_monolith: false,
        footer_height: 0.0,
        footer_pad: -1.0,
        rail_full_height: false,
        night_chrome: false,
        scrollbar_width: 4.0,
        subtle_control_borders: false,
        default_folder_color: rgb(0x5865f2),
        folder_surface: rgba(0),
        inset_composer: false,
        separate_chat_header: false,
        header_height: 0.0,
        full_width_header: false,
        tui_chrome: false,
        rail_cards: false,
        square_scrollbars: false,
        focus_only_input_borders: false,
    };

    #[cfg(test)]
    pub fn apply(&self, window: &YapfastWindow) {
        self.apply_with_font(window, None);
    }

    /// Applies scalar style tokens, optionally overriding `font-family` with a
    /// dynamic user/theme font family name.
    pub fn apply_with_font(&self, window: &YapfastWindow, font_override: Option<&str>) {
        let style = window.global::<yapfast_ui::ThemeStyle>();
        let font = font_override
            .filter(|f| !f.trim().is_empty())
            .unwrap_or(self.font_family);
        if style.get_font_family().as_str() != font {
            style.set_font_family(font.into());
        }
        if (style.get_panel_radius() - self.panel_radius).abs() > f32::EPSILON {
            style.set_panel_radius(self.panel_radius);
        }
        if (style.get_card_radius() - self.card_radius).abs() > f32::EPSILON {
            style.set_card_radius(self.card_radius);
        }
        if (style.get_button_radius() - self.button_radius).abs() > f32::EPSILON {
            style.set_button_radius(self.button_radius);
        }
        if (style.get_input_radius() - self.input_radius).abs() > f32::EPSILON {
            style.set_input_radius(self.input_radius);
        }
        if (style.get_panel_gap() - self.panel_gap).abs() > f32::EPSILON {
            style.set_panel_gap(self.panel_gap);
        }
        if (style.get_window_pad() - self.window_pad).abs() > f32::EPSILON {
            style.set_window_pad(self.window_pad);
        }
        if (style.get_border_width() - self.border_width).abs() > f32::EPSILON {
            style.set_border_width(self.border_width);
        }
        if (style.get_panel_border_width() - self.panel_border_width).abs() > f32::EPSILON {
            style.set_panel_border_width(self.panel_border_width);
        }
        if (style.get_rail_radius() - self.rail_radius).abs() > f32::EPSILON {
            style.set_rail_radius(self.rail_radius);
        }
        if (style.get_server_tile_radius() - self.server_tile_radius).abs() > f32::EPSILON {
            style.set_server_tile_radius(self.server_tile_radius);
        }
        if (style.get_avatar_radius_ratio() - self.avatar_radius_ratio).abs() > f32::EPSILON {
            style.set_avatar_radius_ratio(self.avatar_radius_ratio);
        }
        if (style.get_activity_radius() - self.activity_radius).abs() > f32::EPSILON {
            style.set_activity_radius(self.activity_radius);
        }
        if style.get_button_style() != self.button_style {
            style.set_button_style(self.button_style);
        }
        if style.get_nav_indicator_style() != self.nav_indicator_style {
            style.set_nav_indicator_style(self.nav_indicator_style);
        }
        if style.get_show_dividers() != self.show_dividers {
            style.set_show_dividers(self.show_dividers);
        }
        if style.get_compact_density() != self.compact_density {
            style.set_compact_density(self.compact_density);
        }
        if style.get_flat_surfaces() != self.flat_surfaces {
            style.set_flat_surfaces(self.flat_surfaces);
        }
        if style.get_tooltip_radius() != self.tooltip_radius {
            style.set_tooltip_radius(self.tooltip_radius);
        }
        if style.get_badge_tip_radius() != self.badge_tip_radius {
            style.set_badge_tip_radius(self.badge_tip_radius);
        }
        if style.get_header_style() != self.header_style {
            style.set_header_style(self.header_style);
        }
        if style.get_composer_style() != self.composer_style {
            style.set_composer_style(self.composer_style);
        }
        if style.get_toggle_style() != self.toggle_style {
            style.set_toggle_style(self.toggle_style);
        }
        if style.get_message_inset() != self.message_inset {
            style.set_message_inset(self.message_inset);
        }
        if style.get_message_group_gap() != self.message_group_gap {
            style.set_message_group_gap(self.message_group_gap);
        }
        if style.get_message_cards() != self.message_cards {
            style.set_message_cards(self.message_cards);
        }
        if style.get_mac_window_controls() != self.mac_window_controls {
            style.set_mac_window_controls(self.mac_window_controls);
        }
        if style.get_spotify_dock() != self.spotify_dock {
            style.set_spotify_dock(self.spotify_dock);
        }
        if style.get_midnight_player() != self.midnight_player {
            style.set_midnight_player(self.midnight_player);
        }
        if style.get_server_accent_ring() != self.server_accent_ring {
            style.set_server_accent_ring(self.server_accent_ring);
        }
        if style.get_server_tile_border() != self.server_tile_border {
            style.set_server_tile_border(self.server_tile_border);
        }
        if style.get_fluent_elevation() != self.fluent_elevation {
            style.set_fluent_elevation(self.fluent_elevation);
        }
        if style.get_accent_headings() != self.accent_headings {
            style.set_accent_headings(self.accent_headings);
        }
        if style.get_github_headers() != self.github_headers {
            style.set_github_headers(self.github_headers);
        }
        if style.get_message_dividers() != self.message_dividers {
            style.set_message_dividers(self.message_dividers);
        }
        if style.get_flat_monolith() != self.flat_monolith {
            style.set_flat_monolith(self.flat_monolith);
        }
        if (style.get_footer_height() - self.footer_height).abs() > f32::EPSILON {
            style.set_footer_height(self.footer_height);
        }
        if (style.get_footer_pad() - self.footer_pad).abs() > f32::EPSILON {
            style.set_footer_pad(self.footer_pad);
        }
        if style.get_rail_full_height() != self.rail_full_height {
            style.set_rail_full_height(self.rail_full_height);
        }
        if style.get_night_chrome() != self.night_chrome {
            style.set_night_chrome(self.night_chrome);
        }
        if (style.get_scrollbar_width() - self.scrollbar_width).abs() > f32::EPSILON {
            style.set_scrollbar_width(self.scrollbar_width);
        }
        if style.get_subtle_control_borders() != self.subtle_control_borders {
            style.set_subtle_control_borders(self.subtle_control_borders);
        }
        if style.get_default_folder_color() != self.default_folder_color {
            style.set_default_folder_color(self.default_folder_color);
        }
        if style.get_folder_surface() != self.folder_surface {
            style.set_folder_surface(self.folder_surface);
        }
        if style.get_inset_composer() != self.inset_composer {
            style.set_inset_composer(self.inset_composer);
        }
        if style.get_separate_chat_header() != self.separate_chat_header {
            style.set_separate_chat_header(self.separate_chat_header);
        }
        if (style.get_header_height() - self.header_height).abs() > f32::EPSILON {
            style.set_header_height(self.header_height);
        }
        if style.get_tui_chrome() != self.tui_chrome {
            style.set_tui_chrome(self.tui_chrome);
        }
        if style.get_full_width_header() != self.full_width_header {
            style.set_full_width_header(self.full_width_header);
        }
        if style.get_rail_cards() != self.rail_cards {
            style.set_rail_cards(self.rail_cards);
        }
        if style.get_square_scrollbars() != self.square_scrollbars {
            style.set_square_scrollbars(self.square_scrollbars);
        }
        if style.get_focus_only_input_borders() != self.focus_only_input_borders {
            style.set_focus_only_input_borders(self.focus_only_input_borders);
        }
    }

    /// Returns a copy layered with bounded theme package geometry overrides.
    pub fn with_overrides(&self, overrides: &super::theme_pkg::StyleOverrides) -> Self {
        let mut copy = *self;
        overrides.apply_to(&mut copy);
        copy
    }
}

const DARK_PLUS: Theme = Theme {
    dark: true,
    rail: rgb(0x151517),
    sidebar: rgb(0x18181b),
    panel: rgb(0x2c2b2f),
    chat: rgb(0x1b1b1d),
    stage: rgb(0x1b1b1d),
    raised: rgb(0x2c2b2f),
    field: rgb(0x2c2b2f),
    sunken: rgb(0x151517),
    hover: rgb(0x28262d),
    active: rgb(0x332f3d),
    row_hover: rgb(0x343239),
    line: rgb(0x3b3a3f),
    outline: rgb(0x3b3a3f),
    outline_chat: rgb(0x3b3a3f),
    outline_field: rgb(0x3b3a3f),
    edge: rgb(0x151517),
    text: rgb(0xf2effa),
    secondary: rgb(0xc8c2d6),
    muted: rgb(0xa9a2b8),
    faint: rgb(0x6e6a7a),
    accent: rgb(0xbb86fc),
    accent_hover: rgb(0xd2a8ff),
    on_accent: rgb(0x140d1f),
    accent_soft: rgba(0xbb86fc26),
    mentioned: rgba(0xbb86fc1f),
    mentioned_hover: rgba(0xbb86fc29),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x4ade80),
    loud: rgb(0xfb923c),
    link: rgb(0xcdaef3),
    button_default: rgb(0x2c2b2f),
    button_default_hover: rgb(0x39373f),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x4c4857),
    tooltip: rgb(0x151517),
    avatar: rgb(0x5f5a6e),
};

const DARK_PLUS_STYLE: Style = Style {
    font_family: "",
    panel_radius: 0.0,
    card_radius: 12.0,
    button_radius: 10.0,
    input_radius: 12.0,
    panel_gap: 0.0,
    window_pad: 0.0,
    border_width: 1.0,
    panel_border_width: 0.0,
    rail_radius: 0.0,
    server_tile_radius: 12.0,
    avatar_radius_ratio: 0.5,
    activity_radius: 10.0,
    button_style: 1,
    nav_indicator_style: 1,
    show_dividers: true,
    compact_density: false,
    flat_surfaces: true,
    tooltip_radius: 10.0,
    badge_tip_radius: 10.0,
    header_style: 2,
    composer_style: 0,
    toggle_style: 0,
    message_inset: 12.0,
    message_group_gap: 10.0,
    message_cards: true,
    accent_headings: true,
    subtle_control_borders: true,
    footer_height: 56.0,
    footer_pad: 8.0,
    ..Style::DEFAULT
};

const DISCORD_NIGHT: Theme = Theme {
    dark: true,
    rail: rgb(0x1b1b1b),
    sidebar: rgb(0x161616),
    panel: rgb(0x1b1b1b),
    chat: rgb(0x111111),
    stage: rgb(0x111111),
    raised: rgb(0x202020),
    field: rgb(0x1b1b1b),
    sunken: rgb(0x141414),
    hover: rgb(0x222222),
    active: rgb(0x262626),
    row_hover: rgb(0x141414),
    line: rgb(0x212121),
    outline: rgb(0x212121),
    outline_chat: rgb(0x212121),
    outline_field: rgb(0x212121),
    edge: rgb(0x1b1b1b),
    text: rgb(0xdcddde),
    secondary: rgb(0xcccccc),
    muted: rgb(0x8e9297),
    faint: rgb(0x5e5f66),
    accent: rgb(0xf5c542),
    accent_hover: rgb(0xffd561),
    on_accent: rgb(0x141208),
    accent_soft: rgba(0xf5c54226),
    mentioned: rgba(0xfaa61a0d),
    mentioned_hover: rgba(0xfaa61a14),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x43b581),
    loud: rgb(0xfaa61a),
    link: rgb(0xf8cf5d),
    button_default: rgb(0x1c1c1c),
    button_default_hover: rgb(0x242424),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x2c2c2c),
    tooltip: rgb(0x141414),
    avatar: rgb(0x4f545c),
};

const DISCORD_NIGHT_STYLE: Style = Style {
    font_family: "",
    panel_radius: 0.0,
    card_radius: 5.0,
    button_radius: 3.0,
    input_radius: 0.0,
    panel_gap: 0.0,
    window_pad: 0.0,
    border_width: 1.0,
    panel_border_width: 0.0,
    rail_radius: 0.0,
    server_tile_radius: 4.0,
    avatar_radius_ratio: 0.5,
    activity_radius: 6.0,
    button_style: 4,
    nav_indicator_style: 1,
    show_dividers: false,
    compact_density: true,
    flat_surfaces: true,
    tooltip_radius: 4.0,
    badge_tip_radius: 6.0,
    header_style: 0,
    composer_style: 3,
    toggle_style: 0,
    message_inset: 0.0,
    message_group_gap: 0.0,
    message_cards: false,
    flat_monolith: true,
    night_chrome: true,
    footer_height: 58.0,
    footer_pad: 0.0,
    default_folder_color: rgb(0x9a9ea6),
    folder_surface: rgb(0x1f1f1f),
    ..Style::DEFAULT
};

const SPOTIFY_DISCORD: Theme = Theme {
    dark: true,
    rail: rgb(0x000000),
    sidebar: rgb(0x171717),
    panel: rgb(0x171717),
    chat: rgb(0x171717),
    stage: rgb(0x171717),
    raised: rgb(0x252525),
    field: rgb(0x2c2c2c),
    sunken: rgb(0x141414),
    hover: rgb(0x323232),
    active: rgb(0x3a3a3a),
    row_hover: rgb(0x1f1f1f),
    line: rgb(0x303030),
    outline: rgb(0x303030),
    outline_chat: rgb(0x303030),
    outline_field: rgb(0x404040),
    edge: rgb(0x000000),
    text: rgb(0xf5f5f5),
    secondary: rgb(0xc8c8c8),
    muted: rgb(0xa8a8a8),
    faint: rgb(0x737373),
    accent: rgb(0x1ed760),
    accent_hover: rgb(0x3be477),
    on_accent: rgb(0x041208),
    accent_soft: rgba(0x1ed76026),
    mentioned: rgba(0x1ed7601f),
    mentioned_hover: rgba(0x1ed76029),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x1ed760),
    loud: rgb(0xfb923c),
    link: rgb(0x74caff),
    button_default: rgb(0x2f2f2f),
    button_default_hover: rgb(0x3b3b3b),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x404040),
    tooltip: rgb(0x090909),
    avatar: rgb(0x5e5e5e),
};

const SPOTIFY_DISCORD_STYLE: Style = Style {
    font_family: "",
    panel_radius: 10.0,
    card_radius: 12.0,
    button_radius: 16.0,
    input_radius: 16.0,
    panel_gap: 8.0,
    window_pad: 8.0,
    border_width: 0.0,
    panel_border_width: 0.0,
    rail_radius: 10.0,
    server_tile_radius: 20.0,
    avatar_radius_ratio: 0.5,
    activity_radius: 12.0,
    button_style: 2,
    nav_indicator_style: 2,
    show_dividers: false,
    compact_density: false,
    flat_surfaces: true,
    tooltip_radius: 16.0,
    badge_tip_radius: 14.0,
    header_style: 3,
    composer_style: 2,
    toggle_style: 2,
    message_inset: 0.0,
    message_group_gap: 2.0,
    message_cards: false,
    spotify_dock: true,
    footer_height: 104.0,
    footer_pad: 0.0,
    scrollbar_width: 12.0,
    header_height: 60.0,
    full_width_header: true,
    folder_surface: rgb(0x292929),
    rail_cards: true,
    square_scrollbars: true,
    focus_only_input_borders: true,
    ..Style::DEFAULT
};

const MIDNIGHT: Theme = Theme {
    dark: true,
    rail: rgb(0x14161d),
    sidebar: rgb(0x14161d),
    panel: rgb(0x14161d),
    chat: rgb(0x14161d),
    stage: rgb(0x14161d),
    raised: rgb(0x1f232e),
    field: rgb(0x1e212b),
    sunken: rgb(0x1e212b),
    hover: rgb(0x222632),
    active: rgb(0x282d3b),
    row_hover: rgb(0x1a1d26),
    line: rgb(0x282d3b),
    outline: rgb(0x282d3b),
    outline_chat: rgb(0x282d3b),
    outline_field: rgb(0x282d3b),
    edge: rgb(0x1e212b),
    text: rgb(0xd8dfee),
    secondary: rgb(0xb4bfd8),
    muted: rgb(0x99a6c2),
    faint: rgb(0x636e88),
    accent: rgb(0x7ea9dc),
    accent_hover: rgb(0x96bce8),
    on_accent: rgb(0x101218),
    accent_soft: rgba(0x7ea9dc26),
    mentioned: rgba(0x7ea9dc1f),
    mentioned_hover: rgba(0x7ea9dc29),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x6ac4a8),
    loud: rgb(0xd8b46e),
    link: rgb(0x8cb8e8),
    button_default: rgb(0x1f232e),
    button_default_hover: rgb(0x282d3b),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x363c4f),
    tooltip: rgb(0x101218),
    avatar: rgb(0x555f78),
};

const MIDNIGHT_STYLE: Style = Style {
    font_family: "",
    panel_radius: 14.0,
    card_radius: 14.0,
    button_radius: 10.0,
    input_radius: 12.0,
    panel_gap: 12.0,
    window_pad: 12.0,
    border_width: 0.0,
    panel_border_width: 0.0,
    rail_radius: 14.0,
    server_tile_radius: 14.0,
    avatar_radius_ratio: 0.5,
    activity_radius: 12.0,
    button_style: 4,
    nav_indicator_style: 2,
    show_dividers: false,
    compact_density: false,
    flat_surfaces: false,
    tooltip_radius: 12.0,
    badge_tip_radius: 12.0,
    header_style: 3,
    composer_style: 2,
    toggle_style: 0,
    message_inset: 0.0,
    message_group_gap: 2.0,
    message_cards: false,
    mac_window_controls: true,
    midnight_player: true,
    rail_full_height: true,
    default_folder_color: rgb(0x4e9fac),
    folder_surface: rgb(0x222735),
    inset_composer: true,
    separate_chat_header: true,
    focus_only_input_borders: true,
    footer_height: 58.0,
    footer_pad: 0.0,
    ..Style::DEFAULT
};

const SYSTEM24_FONT: &str = "DM Mono";

const SYSTEM24: Theme = Theme {
    dark: true,
    rail: rgb(0x141416),
    sidebar: rgb(0x141416),
    panel: rgb(0x141416),
    chat: rgb(0x141416),
    stage: rgb(0x141416),
    raised: rgb(0x1d1d21),
    field: rgb(0x1d1d21),
    sunken: rgb(0x101012),
    hover: rgb(0x1f1f24),
    active: rgb(0x232328),
    row_hover: rgb(0x19191d),
    line: rgb(0x2e2e34),
    outline: rgb(0x2e2e34),
    outline_chat: rgb(0x2e2e34),
    outline_field: rgb(0x2e2e34),
    edge: rgb(0x141416),
    text: rgb(0xe4e4e7),
    secondary: rgb(0x94949c),
    muted: rgb(0x787880),
    faint: rgb(0x54545c),
    accent: rgb(0xb497e7),
    accent_hover: rgb(0xc6aef0),
    on_accent: rgb(0x14121a),
    accent_soft: rgba(0xb497e728),
    mentioned: rgba(0xb497e71c),
    mentioned_hover: rgba(0xb497e728),
    danger: rgb(0xdf3137),
    danger_hover: rgb(0xc0282e),
    on_danger: rgb(0xffffff),
    live: rgb(0x27b563),
    loud: rgb(0xf6c177),
    link: rgb(0xb497e7),
    button_default: rgb(0x232328),
    button_default_hover: rgb(0x2e2e35),
    overlay: rgb(0xffffff),
    shimmer: rgba(0xffffff10),
    reply_spine: rgb(0x3a3a42),
    tooltip: rgb(0x18181c),
    avatar: rgb(0x3a3a42),
};

const SYSTEM24_STYLE: Style = Style {
    tui_chrome: true,
    mac_window_controls: false,
    rail_full_height: true,
    separate_chat_header: true,
    square_scrollbars: true,
    scrollbar_width: 4.0,
    font_family: SYSTEM24_FONT,
    header_height: 44.0,
    panel_radius: 0.0,
    card_radius: 2.0,
    button_radius: 2.0,
    input_radius: 0.0,
    panel_gap: 12.0,
    window_pad: 12.0,
    border_width: 2.0,
    panel_border_width: 2.0,
    rail_radius: 0.0,
    server_tile_radius: 0.0,
    avatar_radius_ratio: 0.0,
    activity_radius: 2.0,
    button_style: 3,
    nav_indicator_style: 3,
    show_dividers: false,
    compact_density: true,
    flat_surfaces: true,
    tooltip_radius: 2.0,
    badge_tip_radius: 2.0,
    header_style: 0,
    composer_style: 4,
    toggle_style: 1,
    default_folder_color: rgb(0xb497e7),
    folder_surface: rgb(0x1e1e23),
    message_inset: 0.0,
    message_group_gap: 0.0,
    message_cards: false,
    server_tile_border: false,
    footer_height: 54.0,
    footer_pad: 0.0,
    ..Style::DEFAULT
};

/// A theme Yapfast comes with: the id a layout stores and the name Appearance
/// shows.
pub struct BuiltIn {
    pub id: &'static str,
    pub name: &'static str,
    pub theme: Theme,
    #[cfg_attr(not(test), allow(dead_code))]
    pub style: Style,
}

/// The themes Yapfast comes with, as Appearance lists them: the dark ones, then
/// the light ones. The palettes credited in docs/themes.md are MIT licensed.
pub const BUILT_IN: [BuiltIn; 16] = [
    BuiltIn {
        id: "yap",
        name: "Yap",
        theme: YAP,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "onyx",
        name: "Onyx",
        theme: ONYX,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "bonfire",
        name: "Bonfire",
        theme: BONFIRE,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "dark-plus",
        name: "Dark+",
        theme: DARK_PLUS,
        style: DARK_PLUS_STYLE,
    },
    BuiltIn {
        id: "discord-night",
        name: "DiscordNight",
        theme: DISCORD_NIGHT,
        style: DISCORD_NIGHT_STYLE,
    },
    BuiltIn {
        id: "spotify-discord",
        name: "Spotify Discord",
        theme: SPOTIFY_DISCORD,
        style: SPOTIFY_DISCORD_STYLE,
    },
    BuiltIn {
        id: "midnight",
        name: "Midnight",
        theme: MIDNIGHT,
        style: MIDNIGHT_STYLE,
    },
    BuiltIn {
        id: "system24",
        name: "System24",
        theme: SYSTEM24,
        style: SYSTEM24_STYLE,
    },
    BuiltIn {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        theme: CATPPUCCIN_MOCHA,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "dracula",
        name: "Dracula",
        theme: DRACULA,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "nord",
        name: "Nord",
        theme: NORD,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        theme: GRUVBOX_DARK,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "tokyo-night",
        name: "Tokyo Night",
        theme: TOKYO_NIGHT,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "catppuccin-latte",
        name: "Catppuccin Latte",
        theme: CATPPUCCIN_LATTE,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "rose-pine-dawn",
        name: "Rosé Pine Dawn",
        theme: ROSE_PINE_DAWN,
        style: Style::DEFAULT,
    },
    BuiltIn {
        id: "sakura",
        name: "Sakura",
        theme: SAKURA,
        style: Style::DEFAULT,
    },
];

pub fn find(id: &str) -> Option<&'static BuiltIn> {
    BUILT_IN.iter().find(|theme| theme.id == id)
}

/// Scalar visual geometry + palette defaults for the selectable `CUSTOM THEMES`.
pub struct UiTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub tagline: &'static str,
    pub default_palette: &'static str,
    pub style: Style,
}

/// Visual/layout themes offered separately from colour palettes in Appearance.
pub const UI_THEMES: [UiTheme; 6] = [
    UiTheme {
        id: "default",
        name: "Default",
        tagline: "Standard",
        default_palette: "bonfire",
        style: Style::DEFAULT,
    },
    UiTheme {
        id: "dark-plus",
        name: "Dark+",
        tagline: "Matte & Lavender",
        default_palette: "dark-plus",
        style: DARK_PLUS_STYLE,
    },
    UiTheme {
        id: "discord-night",
        name: "DiscordNight",
        tagline: "Pure Night",
        default_palette: "discord-night",
        style: DISCORD_NIGHT_STYLE,
    },
    UiTheme {
        id: "spotify-discord",
        name: "Spotify Discord",
        tagline: "Pill & Green",
        default_palette: "spotify-discord",
        style: SPOTIFY_DISCORD_STYLE,
    },
    UiTheme {
        id: "midnight",
        name: "Midnight",
        tagline: "Floating Islands",
        default_palette: "midnight",
        style: MIDNIGHT_STYLE,
    },
    UiTheme {
        id: "system24",
        name: "System24",
        tagline: "TUI Grid",
        default_palette: "system24",
        style: SYSTEM24_STYLE,
    },
];

pub fn find_ui_theme(id: &str) -> Option<&'static UiTheme> {
    UI_THEMES.iter().find(|entry| entry.id == id)
}

pub(super) fn retired_theme(id: Option<&str>) -> bool {
    matches!(id, Some("minimalcord" | "discord-dark" | "discord-11"))
}

pub fn chosen_ui_theme(id: Option<&str>) -> &'static UiTheme {
    id.and_then(find_ui_theme).unwrap_or(&UI_THEMES[0])
}

pub fn ui_style(id: Option<&str>) -> Style {
    chosen_ui_theme(id).style
}

fn luma(c: Color) -> f32 {
    0.2126 * (c.red() as f32 / 255.0)
        + 0.7152 * (c.green() as f32 / 255.0)
        + 0.0722 * (c.blue() as f32 / 255.0)
}

fn rgb_dist(a: Color, b: Color) -> u16 {
    a.red()
        .abs_diff(b.red())
        .max(a.green().abs_diff(b.green()))
        .max(a.blue().abs_diff(b.blue())) as u16
}

fn mix_rgb(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    let lerp = |u: u8, v: u8| -> u8 {
        ((u as f32) + ((v as f32) - (u as f32)) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::from_argb_u8(
        0xff,
        lerp(a.red(), b.red()),
        lerp(a.green(), b.green()),
        lerp(a.blue(), b.blue()),
    )
}

/// Adapts non-native `(ui_theme, palette)` surface/frame/input contrast so custom UI
/// chromes keep distinct frames, inputs and dividers without changing native pairs or
/// the core palette identity (`chat`, `panel`, `raised`, `text`, `accent`, `dark`).
pub fn adapt_for_ui(ui_theme_id: Option<&str>, palette_id: &str, mut palette: Theme) -> Theme {
    let ui = chosen_ui_theme(ui_theme_id);
    if ui.id == UI_THEMES[0].id || ui.default_palette == palette_id {
        return palette;
    }

    let dark = palette.dark;
    let base = if dark {
        if luma(palette.panel) < luma(palette.chat) {
            palette.panel
        } else {
            palette.chat
        }
    } else if luma(palette.panel) > luma(palette.chat) {
        palette.panel
    } else {
        palette.chat
    };

    let contrast_line = |colour: Color, bg: Color| -> Color {
        if rgb_dist(colour, bg) >= 14 {
            colour
        } else if dark {
            mix_rgb(bg, palette.text, 0.16)
        } else {
            mix_rgb(bg, palette.text, 0.22)
        }
    };

    match ui.id {
        "spotify-discord" => {
            if dark {
                if luma(palette.edge) >= luma(base) - 0.02 || rgb_dist(palette.edge, base) < 12 {
                    palette.edge = mix_rgb(base, rgb(0x000000), 0.55);
                    if rgb_dist(palette.edge, base) < 8 {
                        palette.edge = rgb(0x000000);
                    }
                }
                palette.rail = palette.edge;
                if rgb_dist(palette.sunken, palette.edge) < 8
                    || luma(palette.sunken) > luma(palette.chat) + 0.01
                {
                    palette.sunken = mix_rgb(palette.chat, palette.edge, 0.45);
                }
                if rgb_dist(palette.field, palette.chat) < 14
                    || rgb_dist(palette.field, palette.raised) < 6
                    || rgb_dist(palette.field, palette.edge) < 10
                {
                    palette.field = mix_rgb(palette.raised, palette.text, 0.08);
                }
            } else {
                if luma(palette.edge) >= luma(base) - 0.025 || rgb_dist(palette.edge, base) < 12 {
                    palette.edge = mix_rgb(base, palette.text, 0.14);
                }
                palette.rail = palette.edge;
                if rgb_dist(palette.sunken, palette.edge) < 8 {
                    palette.sunken = mix_rgb(palette.chat, palette.edge, 0.4);
                }
                if rgb_dist(palette.field, palette.chat) < 12
                    || rgb_dist(palette.field, palette.raised) < 6
                {
                    let lighter = mix_rgb(palette.chat, rgb(0xffffff), 0.55);
                    palette.field = if rgb_dist(lighter, palette.chat) >= 12
                        && rgb_dist(lighter, palette.raised) >= 6
                    {
                        lighter
                    } else {
                        mix_rgb(palette.chat, palette.text, 0.08)
                    };
                }
            }
            if rgb_dist(palette.sidebar, palette.chat) < 6 {
                palette.sidebar =
                    mix_rgb(palette.chat, palette.raised, if dark { 0.22 } else { 0.35 });
            }
        }
        "midnight" => {
            if rgb_dist(palette.edge, palette.chat) < 10
                || rgb_dist(palette.edge, palette.panel) < 10
            {
                palette.edge = if dark {
                    let lifted = mix_rgb(palette.chat, palette.raised, 0.65);
                    if rgb_dist(lifted, palette.chat) >= 12 && rgb_dist(lifted, palette.panel) >= 10
                    {
                        lifted
                    } else {
                        mix_rgb(palette.chat, palette.text, 0.08)
                    }
                } else {
                    mix_rgb(base, palette.text, 0.12)
                };
            }
            if rgb_dist(palette.field, palette.chat) < 10 {
                palette.field = if dark {
                    mix_rgb(palette.raised, palette.text, 0.06)
                } else {
                    mix_rgb(palette.chat, palette.text, 0.08)
                };
            }
        }
        "system24" | "discord-night" | "dark-plus" => {
            if dark
                && (luma(palette.edge) > luma(palette.chat) + 0.02
                    || rgb_dist(palette.edge, palette.chat) < 6)
            {
                palette.edge = mix_rgb(base, rgb(0x000000), 0.45);
            }
            if rgb_dist(palette.field, palette.chat) < 10 {
                palette.field =
                    mix_rgb(palette.raised, palette.text, if dark { 0.08 } else { 0.06 });
            }
        }
        _ => {}
    }

    palette.line = contrast_line(palette.line, palette.chat);
    palette.outline = contrast_line(palette.outline, palette.panel);
    palette.outline_chat = contrast_line(palette.outline_chat, palette.chat);
    palette.outline_field = contrast_line(palette.outline_field, palette.field);
    palette
}

/// Scalar geometry tokens for a theme id (built in, or the base of a custom theme).
#[cfg(test)]
pub fn style_for(id: Option<&str>, custom: &[Custom]) -> Style {
    let Some(id) = id else {
        return BUILT_IN[0].style;
    };
    if let Some(ui) = find_ui_theme(id) {
        return ui.style;
    }
    if let Some(built_in) = find(id) {
        return built_in.style;
    }
    custom
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| {
            find_ui_theme(entry.base)
                .map(|ui| ui.style)
                .or_else(|| find(entry.base).map(|b| b.style))
        })
        .unwrap_or(BUILT_IN[0].style)
}

/// Migrates a legacy saved palette choice into `ui_theme` if it points at one
/// of the 8 custom UI themes (or a fork based on one).
pub fn migrated_ui_theme(theme_id: Option<&str>, custom: &[Custom]) -> Option<String> {
    let id = theme_id?;
    if let Some(ui) = find_ui_theme(id)
        && ui.id != UI_THEMES[0].id
    {
        return Some(ui.id.to_owned());
    }
    custom
        .iter()
        .find(|entry| entry.id == id)
        .and_then(|entry| find_ui_theme(entry.base))
        .filter(|ui| ui.id != UI_THEMES[0].id)
        .map(|ui| ui.id.to_owned())
}

/// A theme Appearance offers, built in or the person's own, and its id.
pub fn lookup<'a>(id: &str, custom: &'a [Custom]) -> Option<(&'a str, Theme)> {
    find(id)
        .map(|built_in| (built_in.id, built_in.theme))
        .or_else(|| {
            custom
                .iter()
                .find(|custom| custom.id == id)
                .map(|custom| (custom.id.as_str(), custom.theme))
        })
}

/// The theme a layout chose, and its id: Yap when it chose none, or one
/// this version doesn't have or the person deleted.
pub fn chosen<'a>(id: Option<&str>, custom: &'a [Custom]) -> (&'a str, Theme) {
    id.and_then(|id| lookup(id, custom))
        .unwrap_or((BUILT_IN[0].id, YAP))
}

/// A colour's name as `ui/theme.slint` and `layout.json` have it.
fn token(name: &str) -> String {
    name.replace('_', "-")
}

/// Where a colour named as `layout.json` has it is in [`Theme::colour`].
fn token_index(token: &str) -> Option<usize> {
    Theme::NAMES.iter().position(|name| {
        name.bytes()
            .map(|byte| if byte == b'_' { b'-' } else { byte })
            .eq(token.bytes())
    })
}

/// A colour written `#rgb`, `#rrggbb` or `#rrggbbaa`, as Slint writes them.
pub fn parse(text: &str) -> Option<Color> {
    let digits = text.trim().strip_prefix('#')?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    match digits.len() {
        3 => {
            let nibble = |shift: u32| ((value >> shift) & 0xf) * 0x11;
            Some(rgb((nibble(8) << 16) | (nibble(4) << 8) | nibble(0)))
        }
        6 => Some(rgb(value)),
        8 => Some(rgba(value)),
        _ => None,
    }
}

/// A colour as `#rrggbb`, or `#rrggbbaa` when it isn't opaque.
pub fn hex(colour: Color) -> String {
    let rgb = colour.as_argb_encoded() & 0xff_ffff;
    match colour.alpha() {
        0xff => format!("#{rgb:06x}"),
        alpha => format!("#{rgb:06x}{alpha:02x}"),
    }
}

/// Converts a Slint `Color` to `(hue 0..360, sat 0..1, val 0..1, alpha 0..1)`.
pub fn rgb_to_hsva(c: Color) -> (f32, f32, f32, f32) {
    let r = f32::from(c.red()) / 255.0;
    let g = f32::from(c.green()) / 255.0;
    let b = f32::from(c.blue()) / 255.0;
    let a = f32::from(c.alpha()) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let h = if delta <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        60.0 * (((g - b) / delta).rem_euclid(6.0))
    } else if (max - g).abs() <= 1e-6 {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    let s = if max <= 1e-6 { 0.0 } else { delta / max };
    (
        h.clamp(0.0, 360.0),
        s.clamp(0.0, 1.0),
        max.clamp(0.0, 1.0),
        a.clamp(0.0, 1.0),
    )
}

/// Converts `(hue 0..360, sat 0..1, val 0..1, alpha 0..1)` to a Slint `Color`.
pub fn hsva_to_rgb(h: f32, s: f32, v: f32, a: f32) -> Color {
    let h = h.rem_euclid(360.0);
    let s = s.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    let a = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match h {
        h if h < 60.0 => (c, x, 0.0),
        h if h < 120.0 => (x, c, 0.0),
        h if h < 180.0 => (0.0, c, x),
        h if h < 240.0 => (0.0, x, c),
        h if h < 300.0 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    Color::from_argb_u8(
        a,
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

/// One of the person's own themes, as a layout keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct Custom {
    /// `custom:` and a number: no built-in id has a colon. See [`tidy`].
    pub id: String,
    pub name: String,
    /// The built-in theme it began as a copy of, whose colours stand in for
    /// any it doesn't name, such as one added since it was saved.
    pub base: &'static str,
    pub theme: Theme,
    pub author: String,
    pub description: String,
    pub base_ui_theme: Option<String>,
    pub style_overrides: super::theme_pkg::StyleOverrides,
}

impl Default for Custom {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            base: BUILT_IN[0].id,
            theme: YAP,
            author: String::new(),
            description: String::new(),
            base_ui_theme: None,
            style_overrides: super::theme_pkg::StyleOverrides::default(),
        }
    }
}

/// A custom theme in `layout.json`: each colour as text, by its name in
/// `ui/theme.slint`.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Stored {
    id: String,
    name: String,
    base: String,
    dark: Option<bool>,
    colours: std::collections::BTreeMap<String, String>,
    author: String,
    description: String,
    base_ui_theme: Option<String>,
    style_overrides: super::theme_pkg::StyleOverrides,
}

impl From<Stored> for Custom {
    fn from(stored: Stored) -> Self {
        let base_id = if retired_theme(Some(&stored.base)) {
            "bonfire"
        } else {
            stored.base.as_str()
        };
        let base = find(base_id).unwrap_or(&BUILT_IN[0]);
        let mut theme = base.theme;
        theme.dark = stored.dark.unwrap_or(theme.dark);
        for (token, text) in &stored.colours {
            if let (Some(slot), Some(colour)) = (
                token_index(token).and_then(|index| theme.colour_mut(index)),
                parse(text),
            ) {
                *slot = colour;
            }
        }
        Self {
            id: stored.id,
            name: stored.name,
            base: base.id,
            theme,
            author: stored.author,
            description: stored.description,
            base_ui_theme: stored
                .base_ui_theme
                .filter(|id| find_ui_theme(id).is_some()),
            style_overrides: stored.style_overrides.sanitized(),
        }
    }
}

impl From<&Custom> for Stored {
    fn from(custom: &Custom) -> Self {
        let colours = Theme::NAMES
            .iter()
            .enumerate()
            .filter_map(|(index, name)| Some((token(name), hex(custom.theme.colour(index)?))))
            .collect();
        Self {
            id: custom.id.clone(),
            name: custom.name.clone(),
            base: custom.base.to_owned(),
            dark: Some(custom.theme.dark),
            colours,
            author: custom.author.clone(),
            description: custom.description.clone(),
            base_ui_theme: custom.base_ui_theme.clone(),
            style_overrides: custom.style_overrides.sanitized(),
        }
    }
}

impl serde::Serialize for Custom {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Stored::from(self).serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Custom {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Stored::deserialize(deserializer).map(Self::from)
    }
}

/// The number in a custom theme's id, if it's one Yapfast gives.
fn custom_number(id: &str) -> Option<u32> {
    id.strip_prefix("custom:")?.parse().ok()
}

/// An id for a new custom theme, after those there are.
pub fn new_id(custom: &[Custom]) -> String {
    let last = custom
        .iter()
        .filter_map(|custom| custom_number(&custom.id))
        .max()
        .unwrap_or(0);
    format!("custom:{}", last + 1)
}

/// Gives a new id to each custom theme from `layout.json` whose id Yapfast
/// wouldn't have given, or that another has, so that ids stay apart from
/// the built-in ones and from each other.
pub fn tidy(custom: &mut [Custom]) {
    let mut seen = std::collections::HashSet::new();
    let unfit: Vec<usize> = (0..custom.len())
        .filter(|&index| {
            custom_number(&custom[index].id).is_none() || !seen.insert(custom[index].id.clone())
        })
        .collect();
    for index in unfit {
        custom[index].id = new_id(custom);
    }
}

/// A theme a new one can start as.
pub struct Start<'a> {
    pub id: &'a str,
    /// The built-in theme it is or began as.
    pub base: &'static str,
    pub name: &'a str,
    pub theme: Theme,
}

/// What a new theme can start as: every theme Appearance offers, in its
/// order.
pub fn starts(custom: &[Custom]) -> impl Iterator<Item = Start<'_>> {
    BUILT_IN
        .iter()
        .map(|built_in| Start {
            id: built_in.id,
            base: built_in.id,
            name: built_in.name,
            theme: built_in.theme,
        })
        .chain(custom.iter().map(|custom| Start {
            id: &custom.id,
            base: custom.base,
            name: &custom.name,
            theme: custom.theme,
        }))
}

thread_local! {
    /// The colour of a mention without one of its own, as `0xrrggbb`: the
    /// theme's link colour. Rows build their markup with it, outside the
    /// window, on the window's thread.
    static MENTION: Cell<u32> = const { Cell::new(0x64adf6) };
    /// The theme's text and muted colours, the same way, for a notice's
    /// name, links and time.
    static TEXT: Cell<u32> = const { Cell::new(0xf2f3f5) };
    static MUTED: Cell<u32> = const { Cell::new(0x949ba4) };
}

pub fn mention_color() -> u32 {
    MENTION.get()
}

pub fn text_color() -> u32 {
    TEXT.get()
}

pub fn muted_color() -> u32 {
    MUTED.get()
}

impl Theme {
    /// Shows the window in these colours. Returns whether colours that rows
    /// carry in their markup change, as rows built before have the old ones.
    pub fn apply(&self, window: &YapfastWindow) -> bool {
        self.set(&window.global::<yapfast_ui::Theme>());
        let rgb = |colour: Color| colour.as_argb_encoded() & 0xff_ffff;
        // Bonfire draws a mention's text as Discord's dark theme does, a light
        // blurple; the other themes use their link colour.
        let mention_colour = if self.dark && rgb(self.link) == rgb(BONFIRE.link) {
            0xc9cdfb
        } else {
            rgb(self.link)
        };
        let mention = MENTION.replace(mention_colour) != mention_colour;
        let text = TEXT.replace(rgb(self.text)) != rgb(self.text);
        let muted = MUTED.replace(rgb(self.muted)) != rgb(self.muted);
        mention || text || muted
    }
}

/// Localized short description for a built-in palette.
fn palette_description(id: &str) -> &'static str {
    match id {
        "yap" => super::i18n::tr(
            "Graphite surfaces with warm marigold accent",
            "Графитовые панели и тёплый золотой акцент",
        ),
        "onyx" => super::i18n::tr(
            "Pure black OLED contrast and white ink",
            "Чистый чёрный OLED-контраст и белый текст",
        ),
        "bonfire" => super::i18n::tr(
            "Classic dark slate with blurple buttons",
            "Классический тёмный сланец и сине-фиолетовый акцент",
        ),
        "dark-plus" => super::i18n::tr(
            "Soft matte grey with lavender controls",
            "Мягкий матовый серый с лавандовыми кнопками",
        ),
        "discord-night" => super::i18n::tr(
            "Deep monochrome night surfaces",
            "Глубокие монохромные ночные поверхности",
        ),
        "spotify-discord" => super::i18n::tr(
            "Charcoal background with signature green",
            "Угольный фон с фирменным зелёным акцентом",
        ),
        "midnight" => super::i18n::tr(
            "Deep navy ink and cyan highlights",
            "Глубокий тёмно-синий с голубыми акцентами",
        ),
        "system24" => super::i18n::tr(
            "Matte charcoal TUI with lavender accents",
            "Матовый графитовый TUI с лавандовыми акцентами",
        ),
        "catppuccin-mocha" => super::i18n::tr(
            "Warm espresso pastel dark palette",
            "Тёплая пастельная тёмная палитра Mocha",
        ),
        "dracula" => super::i18n::tr(
            "Purple-tinted dark theme with vivid pink",
            "Тёмная тема с фиолетовым оттенком и розовым акцентом",
        ),
        "nord" => super::i18n::tr(
            "Muted arctic blues and polar slate",
            "Сдержанные арктические синие тона Nord",
        ),
        "gruvbox-dark" => super::i18n::tr(
            "Retro warm earth tones and amber ink",
            "Тёплые ретро-тона и янтарные акценты",
        ),
        "tokyo-night" => super::i18n::tr(
            "Neon dusk indigo for long sessions",
            "Вечернее неоновое индиго Tokyo Night",
        ),
        "catppuccin-latte" => super::i18n::tr(
            "Balanced bright light pastel palette",
            "Сбалансированная светлая пастельная палитра",
        ),
        "rose-pine-dawn" => super::i18n::tr(
            "Soft warm cream paper with rose ink",
            "Мягкая кремовая бумага с розовым акцентом",
        ),
        "sakura" => super::i18n::tr(
            "Light blossom theme with coral highlights",
            "Светлая тема с нежно-розовыми акцентами",
        ),
        _ => "",
    }
}

/// Appearance's cards: each theme's name and the colours its preview draws
/// with, the built-in ones first.
pub fn cards(custom: &[Custom]) -> ModelRc<yapfast_ui::ThemeCard> {
    let card = |id: &str, name: &str, description: &str, custom: bool, theme: &Theme| {
        yapfast_ui::ThemeCard {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            custom,
            rail: theme.rail,
            sidebar: theme.sidebar,
            chat: theme.chat,
            raised: theme.raised,
            accent: theme.accent,
            text: theme.text,
            muted: theme.muted,
        }
    };
    let cards: Vec<_> = BUILT_IN
        .iter()
        .map(|built_in| {
            card(
                built_in.id,
                built_in.name,
                palette_description(built_in.id),
                false,
                &built_in.theme,
            )
        })
        .chain(custom.iter().map(|custom| {
            let desc = if custom.description.trim().is_empty() {
                super::i18n::tr("Custom theme", "Пользовательская тема")
            } else {
                custom.description.as_str()
            };
            card(&custom.id, &custom.name, desc, true, &custom.theme)
        }))
        .collect();
    ModelRc::new(VecModel::from(cards))
}

/// Visual custom themes offered separately from colour palettes in Appearance.
pub fn ui_theme_cards() -> ModelRc<yapfast_ui::UiThemeCard> {
    let cards: Vec<_> = UI_THEMES
        .iter()
        .enumerate()
        .map(|(index, ui)| {
            let palette = find(ui.default_palette)
                .map(|built_in| built_in.theme)
                .unwrap_or(YAP);
            let name = match ui.id {
                "default" => super::i18n::tr("Default", "Стандартная"),
                _ => ui.name,
            };
            let tagline = match ui.id {
                "default" => super::i18n::tr("Standard", "Стандарт"),
                "dark-plus" => super::i18n::tr("Matte & Lavender", "Матовый лавандовый"),
                "discord-night" => super::i18n::tr("Pure Night", "Чистая ночь"),
                "spotify-discord" => super::i18n::tr("Pill & Green", "Капсулы и зелёный"),
                "midnight" => super::i18n::tr("Floating Islands", "Парящие острова"),
                "system24" => super::i18n::tr("TUI Grid", "TUI-сетка"),
                _ => ui.tagline,
            };
            let description = match ui.id {
                "default" => super::i18n::tr(
                    "Balanced native layout, compact spacing",
                    "Сбалансированная компоновка без лишних рамок",
                ),
                "dark-plus" => super::i18n::tr(
                    "Card messages, subtle borders, pill accents",
                    "Карточки сообщений, мягкие рамки и капсулы",
                ),
                "discord-night" => super::i18n::tr(
                    "Ultra-flat dark chrome with inset composer",
                    "Ультраплоский ночной стиль с углублённым вводом",
                ),
                "spotify-discord" => super::i18n::tr(
                    "Rounded media aesthetic with bottom dock",
                    "Округлая медиа-эстетика с нижней панелью",
                ),
                "midnight" => super::i18n::tr(
                    "Floating rounded panels with open gaps",
                    "Отдельные скруглённые панели с отступами",
                ),
                "system24" => super::i18n::tr(
                    "Monospace labeled TUI boxes with square avatars",
                    "Моноширинные TUI-панели с рамками и квадратными аватарами",
                ),
                _ => "",
            };
            yapfast_ui::UiThemeCard {
                id: ui.id.into(),
                name: name.into(),
                tagline: tagline.into(),
                description: description.into(),
                style_kind: index as i32,
                rail: palette.rail,
                sidebar: palette.sidebar,
                chat: palette.chat,
                raised: palette.raised,
                accent: palette.accent,
                text: palette.text,
                muted: palette.muted,
                panel_gap: ui.style.panel_gap,
                panel_radius: ui.style.panel_radius,
                button_radius: ui.style.button_radius,
                border_width: ui.style.panel_border_width.max(ui.style.border_width),
                left_bar: ui.style.nav_indicator_style == 1 || ui.style.nav_indicator_style == 3,
                avatar_round: ui.style.avatar_radius_ratio >= 0.45,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(cards))
}

/// Appearance's theme editor while it's open: the theme as edited so far,
/// and a row for each colour, the model it lends the window until it closes.
pub struct Editor {
    /// The custom theme being edited, by id; `None` for a new one.
    pub editing: Option<String>,
    pub base: &'static str,
    pub theme: Theme,
    pub author: String,
    pub description: String,
    pub base_ui_theme: String,
    pub style_overrides: super::theme_pkg::StyleOverrides,
    pub selected_colour: usize,
    rows: Rc<VecModel<yapfast_ui::ThemeColour>>,
}

impl Editor {
    pub fn new(editing: Option<String>, base: &'static str, theme: Theme) -> Self {
        let editor = Self {
            editing,
            base,
            theme,
            author: String::new(),
            description: String::new(),
            base_ui_theme: UI_THEMES[0].id.to_owned(),
            style_overrides: super::theme_pkg::StyleOverrides::default(),
            selected_colour: 0,
            rows: Rc::default(),
        };
        editor.fill();
        editor
    }

    pub fn from_custom(custom: &Custom) -> Self {
        let mut editor = Self::new(Some(custom.id.clone()), custom.base, custom.theme);
        editor.author = custom.author.clone();
        editor.description = custom.description.clone();
        editor.base_ui_theme = custom
            .base_ui_theme
            .clone()
            .unwrap_or_else(|| UI_THEMES[0].id.to_owned());
        editor.style_overrides = custom.style_overrides.sanitized();
        editor
    }

    /// Writes every row again, which also gives each field its text anew.
    fn fill(&self) {
        let rows: Vec<_> = Theme::NAMES
            .iter()
            .enumerate()
            .filter_map(|(index, name)| {
                let colour = self.theme.colour(index)?;
                Some(yapfast_ui::ThemeColour {
                    name: token(name).into(),
                    colour,
                    hex: hex(colour).into(),
                    wrong: false,
                })
            })
            .collect();
        self.rows.set_vec(rows);
    }

    pub fn rows(&self) -> ModelRc<yapfast_ui::ThemeColour> {
        ModelRc::from(self.rows.clone())
    }

    /// Starts again from another theme's colours.
    pub fn restart(&mut self, base: &'static str, theme: Theme) {
        self.base = base;
        self.theme = theme;
        self.fill();
    }

    /// Takes a colour's text as typed: the theme takes the colour if it is
    /// one, and the row says so if not. Returns whether the theme changed.
    pub fn edit(&mut self, index: usize, text: &str) -> bool {
        let Some(mut row) = self.rows.row_data(index) else {
            return false;
        };
        let colour = parse(text);
        row.hex = text.into();
        row.wrong = colour.is_none();
        row.colour = colour.unwrap_or(row.colour);
        self.rows.set_row_data(index, row);
        match (colour, self.theme.colour_mut(index)) {
            (Some(colour), Some(slot)) if *slot != colour => {
                *slot = colour;
                true
            }
            _ => false,
        }
    }

    /// Updates row `index` from HSV + Alpha sliders and synchronizes its hex text.
    pub fn set_hsva(&mut self, index: usize, h: f32, s: f32, v: f32, a: f32) -> bool {
        let colour = hsva_to_rgb(h, s, v, a);
        let Some(mut row) = self.rows.row_data(index) else {
            return false;
        };
        row.colour = colour;
        row.hex = hex(colour).into();
        row.wrong = false;
        self.rows.set_row_data(index, row);
        match self.theme.colour_mut(index) {
            Some(slot) if *slot != colour => {
                *slot = colour;
                true
            }
            _ => false,
        }
    }

    /// Effective Slint style combining chosen `base_ui_theme` and overrides.
    pub fn effective_style(&self) -> Style {
        ui_style(Some(self.base_ui_theme.as_str())).with_overrides(&self.style_overrides)
    }

    /// Whether every field holds a colour.
    pub fn valid(&self) -> bool {
        !self.rows.iter().any(|row| row.wrong)
    }
}
