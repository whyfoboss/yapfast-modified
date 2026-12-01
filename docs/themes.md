# Themes

Settings → Appearance is split into two independent sections: **CUSTOM THEMES**
(full structural visual presets) and **COLOUR PALETTE** (built-in colour palettes
and the custom colour editor). Each built-in UI theme (`UI_THEMES` in
`src/ui/theme.rs`) applies scalar geometry and layout tokens through the Slint
global `ThemeStyle` (`ui/theme.slint`: `font-family`, panel/card/button/input/rail
radii, server tile radius, circular avatar radius ratio (`0.5` across all built-in
UI themes), activity radius, panel gap and window padding, border widths, button
style, navigation indicator style, divider visibility, compact density, flat
surface flags, aligned footer tokens (`footer-height`, `footer-pad`), `rail-full-height`,
`night-chrome`, `scrollbar-width`, `subtle-control-borders`, `separate-chat-header`,
`header-height`, `full-width-header`, `rail-cards`, `square-scrollbars`,
`focus-only-input-borders`, plus the custom chrome tokens `mac-window-controls`,
`spotify-dock`, `server-accent-ring`, `server-tile-border`, `fluent-elevation`,
`accent-headings`, `github-headers`, `message-dividers`, and `flat-monolith`),
while the active colour palette populates `Theme` and sets std-widgets/scrollbar
dark mode. Custom chrome binds exclusively to `Theme.*` tokens (except `Midnight`'s
three clickable macOS traffic-light dots `#ff5f56`, `#ffbd2e`, `#27c93f`) so
changing palettes or editing colours recolors every custom UI theme seamlessly.
Scrollbars stay slim `4 px` thumbs inside a `10 px` transparent track without
end buttons or hover expansion (`accent-headings` tints them violet), while
`square-scrollbars` + `spotify-dock` uses flush `12 px` square theme-tinted bars
(`Theme.hover` / `Theme.active` / `Theme.line`). Across all standard and custom UI
themes (except `System24`, which uses `"> "` uppercase `"Consolas"` headings),
category and member group headings render in their natural server case in the
unified UI typeface (`Inter Variable`, `12 px`, weight `600`) for clean Latin
and Cyrillic legibility. On
server and folder tiles, hover `Accent Sweep` underlines are suppressed when
`server-tile-border` or `server-accent-ring` is enabled.

The Marketplace in Appearance lists the six built-in interface themes
offline. Review opens a 30-second temporary preview. Keep applies the
built-in theme and saves it. Cancel and timeout restore the previous
appearance. The installed colour palettes and saved user themes remain
in Appearance.

Choosing a built-in UI theme (`Default`, `Dark+`, `DiscordNight`, `Spotify Discord`,
`Midnight`, `System24`)
switches `layout.ui_theme` (applying its structural `ThemeStyle`, selecting its signature
palette, and translating theme card taglines live according to `layout.language`).
Switching colour palettes (`layout.theme`) or opening/saving the colour editor
changes `Theme` colours **without overwriting** the active custom UI theme or its
geometry/typography/avatar/button style. Legacy
`layout.json` files without `ui_theme` automatically migrate matching built-in IDs
to their corresponding custom UI theme while preserving colour choices (and retired
`minimalcord`, `discord-dark` and `discord-11` entries migrate to `default` / `bonfire`).

On Windows, changes to the active theme's accent or `on-accent` immediately
update the live in-memory window and tray icons (including while previewing in
the colour editor or `Start from` presets). Saving or switching a theme
additionally persists the Toast icon and desktop shortcuts:

- the running window's small and large Win32 `HICON` via `SendMessageW(WM_SETICON)`
  and `SetClassLongPtrW(GCLP_HICON/GCLP_HICONSM)` (destroying replaced handles),
- the notification-area tray icon via `NIM_MODIFY` (`src/tray.rs`),
- on saved theme application (never during live preview or `Cancel`), the
  Windows Toast notification icon (`notifications/icon.png`),
- the integrated custom title bar logo (`WindowBar` renders `logo.svg` in
  `Theme.accent` and `Theme.on-accent`), and
- on saved theme application, matching Start Menu, Desktop, and pinned Taskbar
  `.lnk` shortcuts using a versioned multi-size `.ico` (`v2-{accent}-{fg}.ico`
  with 16, 32, 48, 64 and 256 px PNG entries, pruning older generated `.ico`
  files after a successful refresh) followed by `SHChangeNotify`
  (`SHCNE_UPDATEITEM` + `SHCNE_ASSOCCHANGED`). Windows Explorer/Taskbar caches
  may still hold old shortcut thumbnails until shell refresh; the executable's
  embedded resource icon stays unchanged.

The Spotify Discord dock uses the selected Windows media session and its
transport controls. Known music apps can supply a paused track even if SMTC
reports `Unknown` instead of `Music`. Browser and generic WebView2 sessions
require matching live music RPC metadata, unless audio session inspection or the
non-WebView2 ancestor process tree resolves an unambiguous trusted music host
(such as `soundcloud-rs.exe`, even alongside unrelated WebView2 hosts). Video
sessions and unrecognized sources stay out of the dock.

## Custom themes

New theme opens an editor on a copy of the theme shown. The basic controls
edit its base, dark appearance, accent, chat background, and text colour.
Advanced settings list the individual colours by name from
`ui/theme.slint`, with a swatch and its hex, which takes `#rgb`, `#rrggbb` or
`#rrggbbaa` and marks anything else. Each change shows at once, so the whole
window is the preview. Save keeps the theme and chooses it; Cancel, leaving
Appearance or closing settings shows the theme from before. A saved theme's
card has a pencil that opens it again to rename, change or delete it;
deleting the chosen one shows Yap. A window rebuilt while the editor is open,
as closing to the [tray](tray.md) does, drops the unsaved edit.

`layout.json` keeps them in `custom_themes`. Optional font and sound overrides are recorded separately
in `theme_media` for the matching theme ID. An unset override inherits the
active application setting and then the built-in default. Font files and
audio assets are installed locally and stay out of exported visual theme
packages. Clearing an override removes the theme's association with the
asset, so references shared by other themes can keep working.

A visual theme in `custom_themes` looks like this:

```json
{
  "id": "custom:1",
  "name": "Plum",
  "base": "yap",
  "dark": true,
  "colours": { "rail": "#111215", "chat": "#2a1a3a", "row-hover": "#1a1b20" }
}
```

`base` is the built-in theme the first copy came from (a copy of a custom
theme takes its base). Yapfast writes every colour, but a colour that's missing,
such as one added in a later version, or that isn't a colour, takes the
base's value, and a name Yapfast doesn't know is ignored, so themes survive new
colours. Ids are `custom:` and a number, and no built-in id has a colon, so
they can't collide; on reading, Yapfast gives a fresh one to any custom theme
whose id isn't of that form or repeats another's. The editor's rows are a
Slint model only while it's open; otherwise a custom theme costs its parsed
colours and a card.

| Theme | Id | Dark | Accent | From |
| --- | --- | --- | --- | --- |
| Yap | `yap` | yes | marigold | Yapfast's own, the default |
| Onyx | `onyx` | yes | white | Yapfast's own, black and white |
| Bonfire | `bonfire` | yes | blurple | Discord's Dark theme |
| Dark+ | `dark-plus` | yes | Pink-lavender (`#bb86fc`) | Deep slate `#1b1b1d`/`#18181b` grounds with lighter `#2c2b2f` unified rounded author-group message islands (`message-cards: true`, `message-inset: 12 px`, `message-group-gap: 10 px`, `12 px` outer perimeter borders without internal seams), matte recessed embeds/code/files, `#bb86fc`/`#cdaef3` lavender headings and placeholders (`accent-headings`), floating aligned `56 px` footer (`footer-pad: 8 px`), and neutral subtle borders (`subtle-control-borders`) |
| DiscordNight | `discord-night` | yes | Warm yellow-amber (`#f5c542`, dark `#141208` `on-accent`, `#f8cf5d` links) | Matte `#111111` chat, matching `#161616` left sidebar and right `MemberPanel`, and seamless `#1b1b1b` rail/`VoiceDock`/account/`composer` (`night-chrome`, `flat-monolith`, `show-dividers: false`), `58 px` footer, centered role headers with full-width underlines, liquid gliding left-edge accent bar across channel and settings navigation when Better Animations is enabled (instant snap under Reduced Motion or Better Animations off), and a compact `4 px` `Theme.sidebar` `ProfileCard` (plus matte `AccountPopover`) with centered name/handle/status, `2 px` left-barred `ROLE` chips, `NOTE`, and flush `Theme.sunken` bottom message bar |
| Spotify Discord | `spotify-discord` | yes | Spotify green (`#1ed760`) | Two aligned `Theme.raised` `60 px` headers with the sidebar gap between them. The right header joins chat and the open dock (`full-width-header`), with a compact `Theme.chat` account card and `10 px` corners (`36 px` avatar, neutral `20 px` controls close to the account name, `Theme.accent` mute/deafen indicators), split `Theme.panel` `ServerRail` islands (`rail-cards`) on `Theme.rail`, opaque `Theme.hover`/`Theme.line` folders, full-width `Theme.rail` `104 px` bottom bar (`Theme.edge` top seam) with an optically centered `play.svg` inside the `60×60 px` music-only SMTC player (`MediaPlayer` + `SmtcController`) + centered `50 px` pill composer (`25 px` radius), collapsing bottom composer reserve cleanly when `!composer-shown` (`180 ms` via `Looks.better-animations` or `0 ms` snap), flush `12 px` square scrollbars (`square-scrollbars`), and focus-only `1 px` input borders (`focus-only-input-borders`) |
| Midnight | `midnight` | yes | soft periwinkle (`#7ea9dc`) | Inverted Midnight hierarchy (`#14161d` dark panel islands over `#1e212b` outer `12 px` slate gaps and `sunken`/`field` inputs), zero panel/control/divider borders (`border-width: 0`, `panel-border-width: 0`, `show-dividers: false`), separated `14 px` header island (`separate-chat-header`), interactive macOS traffic-light dots (`mac-window-controls`), standard aligned channel rows (no left selection dot), opaque `#222735` folders with a muted teal default icon tint and custom colours retained, an inset composer on the chat surface, and focus-only `1 px` input borders (`focus-only-input-borders`) |
| System24 | `system24` | yes | Softened emerald (`#58b88a`) | Non-overlapping `18 px` embedded `TuiHeaderBar` ribbons (`[SERVERS]`, `[CHANNELS]`, `[MEMBERS]`, `[CHAT]`, `[+]`), inline `>_` terminal composer prompt, unified `Inter Variable` body/Cyrillic typography with `"Consolas"` reserved for TUI headers/headings, `1 px` terminal frames, square accent scrollbars, focus outline on the console composer, and an aligned `58 px` footer |
| Catppuccin Mocha | `catppuccin-mocha` | yes | mauve | [Catppuccin](https://github.com/catppuccin/catppuccin) |
| Dracula | `dracula` | yes | purple | [Dracula](https://draculatheme.com/contribute) |
| Nord | `nord` | yes | frost nord8 | [Nord](https://www.nordtheme.com/docs/colors-and-palettes) |
| Gruvbox Dark | `gruvbox-dark` | yes | orange | [Gruvbox](https://github.com/morhetz/gruvbox) |
| Tokyo Night | `tokyo-night` | yes | blue | [Tokyo Night](https://github.com/tokyo-night/tokyo-night-vscode-theme), Night style |
| Catppuccin Latte | `catppuccin-latte` | no | mauve | [Catppuccin](https://github.com/catppuccin/catppuccin) |
| Rosé Pine Dawn | `rose-pine-dawn` | no | rose | [Rosé Pine](https://rosepinetheme.com/palette/) |
| Sakura | `sakura` | no | blossom pink | Yapfast's own |

Onyx is Yapfast's own black-and-white theme: pure black grounds, raised
surfaces at `#0a0a0a`, `#111111` and `#1a1a1a`, `#2a2a2a` lines, white text
and a white accent. Colour is kept only where it carries meaning: presence
dots, danger, live voice, mention and unread badges, and the role colours
servers set. Mention rows and links are monochrome, and scrims and shadows
over media stay literal, as in every theme.

Its contrast, from `onyx_text_is_readable_on_every_surface` (WCAG 2.1):

| Colour | rail | sidebar | panel | chat | raised | field | hover | active | row-hover | menu | composer |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| text | 21.00 | 19.80 | 19.80 | 21.00 | 18.88 | 19.80 | 17.40 | 17.40 | 19.80 | 18.10 | 19.56 |
| secondary | 8.03 | 7.57 | 7.57 | 8.03 | 7.22 | 7.57 | 6.66 | 6.66 | 7.57 | 6.92 | 7.48 |
| muted | 6.08 | 5.73 | 5.73 | 6.08 | 5.47 | 5.73 | 5.04 | 5.04 | 5.73 | 5.24 | 5.67 |
| faint | 3.66 | 3.45 | 3.45 | 3.66 | 3.29 | 3.45 | 3.03 | 3.03 | 3.45 | 3.15 | 3.41 |
| link | 13.48 | 12.71 | 12.71 | 13.48 | 12.12 | 12.71 | 11.17 | 11.17 | 12.71 | 11.62 | 12.56 |
| danger | 5.61 | 5.29 | 5.29 | 5.61 | 5.04 | 5.29 | 4.65 | 4.65 | 5.29 | 4.83 | 5.22 |
| success | 6.60 | 6.22 | 6.22 | 6.60 | 5.94 | 6.22 | 5.47 | 5.47 | 6.22 | 5.69 | 6.15 |
| focus ring (accent) | 21.00 | 19.80 | 19.80 | 21.00 | 18.88 | 19.80 | 17.40 | 17.40 | 19.80 | 18.10 | 19.56 |
| mention (text on row) | 18.73 | 17.22 | 17.22 | 18.73 | 15.91 | 17.22 | 14.35 | 14.35 | 17.22 | 15.13 | 16.86 |

`faint` is de-emphasised text and icons, held to at least 2.5:1 like the
other themes; the focus ring is held to 3:1. The filled states are not
surface-dependent:

| State | Against | Ratio |
| --- | --- | --- |
| on-accent | accent | 21.00 |
| on-danger (also a mention badge) | danger | 5.61 |
| on-danger | danger-hover | 6.96 |

The palettes of Catppuccin, Dracula, Nord, Gruvbox, Tokyo Night and Rosé Pine
are published under the MIT licence; thanks to their authors. For Tokyo
Night, the steps between its grounds and text (bg_highlight, fg_gutter, dark3,
dark5) are named as folke's tokyonight.nvim names them. Yapfast takes their
colours, not their names for UI parts, so each mapping is Yapfast's:

- The ground steps go rail, sidebar, chat from the deepest to the one text
  sits on, with raised surfaces (popovers, reactions, stage tiles) and the
  composer one step off the chat. Where a palette has no shade below its
  background (Nord's nord0, Tokyo Night's bg_dark), the rail, panel and edge
  darken it, and hover and some row grounds are halfway mixes of two palette
  colours.
- Text, secondary, muted and faint take the palette's text ramp; faint keeps
  at least 2.5:1 against the sidebar, near Yap's 2.8:1.
- Content on the accent and on red (on-accent, on-danger) takes the palette's
  darkest or lightest colour, whichever reads; on pastel accents, as in
  Catppuccin and Tokyo Night, that's dark.
- Light themes wash hovers with a dark overlay (black, or the palette's text
  colour) instead of white, sweep skeletons with a white band, and draw the
  tooltip light, since its text is the theme's text colour.

Bonfire maps Discord's Dark theme from the CSS variables of its web client
(`.theme-dark` with `.theme-darker`, which is what its settings call Dark;
`.theme-dark` alone is Ash, `.theme-midnight` Onyx), read from the public
bundle: the rail and sidebar are `--background-base-lowest` (#121214), the chat
`--background-base-lower` (#1a1a1e), the account panel and composer
`--background-base-low` (#202024), raised surfaces and the tooltip
`--background-surface-high` (#242429), text `--text-default`, muted
`--text-muted`, links `--text-link`, the accent
`--control-primary-background-default` (blurple, #5865f2, hover #4452bb, white
on it), red `--control-critical-primary-background-default` (#d22d39), live
`--status-positive`, and hovers, selections, lines and secondary buttons the
`--interactive-background-*`, `--border-subtle` and
`--control-secondary-background-*` washes laid over their grounds. It carries
no Discord name or logo.

Discord role colours stay as servers set them, and some read faintly on a
light theme; Yapfast doesn't adjust them yet.

## Application and tray icons

Appearance settings let you pick how the window/taskbar icon and system tray
icon are rendered (`src/icon.rs`, `src/tray.rs`, `src/notify.rs`):

- `IconChoice::FollowTheme` (default) tints the Yapfast SVG logo to the active
  theme's `accent` and `on-accent` colours.
- `IconChoice::Default` keeps the default marigold Yapfast logo regardless of
  the active theme.
- `IconChoice::Theme { id }` pins the icon to any built-in or saved custom
  palette (`layout.json` stores `app_icon`, `tray_uses_app_icon`, `tray_icon`).
- `IconChoice::Custom { path }` imports `PNG`, `ICO`, `JPEG`, or `WebP` images up
  to `8 MiB` and `4096 x 4096`, center-crop/normalizes them into a `256 x 256`
  RGBA canvas stored atomically under `<root>/icons/`, and validates them before
  replacing any existing custom file.

On Windows, live mentions and unread unmuted DMs draw a `1..=9` or `9+` unread
counter badge onto `ICON_BIG` (taskbar icon) while freeing superseded `HICON`
handles with `DestroyIcon` on badge updates, window close, and shutdown. When
`tray_uses_app_icon` is off, the tray icon chooses its own `IconChoice` and
composites an unread dot for both themed SVG and custom image icons on Windows
and Linux (`ksni`).
