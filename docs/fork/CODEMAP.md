# Fork code map

Verified by reading the checkout on 2026-11-09 (branch `main`, commit before
the fork docs). Paths are relative to the repository root. Line numbers are
starting points, not API guarantees. Items marked UNVERIFIED were not exercised
in this session.

## Flow in one line

`ui/*.slint` callback -> `src/ui/callbacks.rs` -> `Action` (or `Command`) ->
`crates/yapfast-core/src/application.rs::dispatch` -> `Effect` / `Command` ->
`crates/yapfast-discord/src/service.rs` -> gateway/HTTP -> `Event`/`Live` ->
`Application::apply` -> `src/ui/refresh.rs` -> models and properties in Slint.

The UI crate is `crates/yapfast-ui`; it compiles `ui/yapfast.slint` from
`crates/yapfast-ui/build.rs`. Rust UI code lives in `src/ui.rs` and `src/ui/`.

## 1. Settings screens and persistence

- Files: `ui/settings.slint`, `src/ui.rs`, `src/ui/callbacks.rs`,
  `src/ui/appearance.rs`, `docs/chat-ui.md`.
- `SettingsScreen` (`ui/settings.slint:356`) owns `settings-section`; 4 is
  Discord, 9 is Plugins. `SettingsFrame` (`:400`) and `SettingsNavigation` show the rail.
  Rows with Discord come from `with-discord` (`:373`); without it,
  `without-discord`.
- Plugins page: `PluginsSettings` (`ui/settings.slint`) groups behavioral
  plugins and extensions: Better Animations (persisted `settings_expanded` and
  migrated v1 `BetterAnimSettings` in `Layout.anim`, selective 4-tile
  `AnimPreviewStage` Live Preview, `Server & DM Switch` presets `Slide`/`Iris`/`Whip-Flip`,
  `Channel Switch` presets `Slide`/`Cube Turn`/`Iris`/`Whip-Flip`, continuous `340 ms`
  clipped vertical `Cube Turn` showing up to 10 live `outgoing-cube-messages`,
  directional `Layer Build` menu entrances in `Popup`,
  composer and voice dock height reveals driven by the Sidebar motion setting,
  `SlidingPanel` `16 ms` open + fixed `panel-width` without child reflow,
  full-row `ChannelRow` `Lift`, `Point Bloom`, `MessageContent` entrances under
  `Popup.fade == false`, settled-state `drop-shadow-blur` gating), built-in
  `SmoothCaret` (`ui/controls.slint`, `ui/composer.slint`), opt-in High-FPS /
  Ultra-Smooth Animations (`12 ms` tick / `10 ms` min emoji delay with Software
  renderer warning & "Open Advanced" button), Read All Notifications Button, Role
  Colours Everywhere, Message Logger (with Clear Log), Show Hidden Channels, Don't
  Show When You're Typing, Custom Activity (off by default), Server Member Count,
  Extended Volume (`extended_volume_plugin` in `Layout`, off by default; keeps User
  and Stream sliders capped at 200% when off, unlocks 400% with transparent
  `soft_clip` limiting and `100%` + `200%` ticks/snaps on `VolumeSlider` when on),
  and an **Experimental** section containing Fake Deafen (`fake_deafen_plugin` in
  `Layout`, off by default, using redesigned undercover headphones+mask icons
  `ui/icons/fake-deafen.svg` and `ui/icons/fake-deafen-on.svg`).
- Read All button: `ReadAllButton` (`ui/rail.slint:845`) is placed in `ServerRail`
  below the DM item and above the server list separator. Always renders literal
  `"read all"` across locales when `read_all_notifications_button` is on.
  Dispatches `Action::ReadAllNotifications`
  (`crates/yapfast-core/src/application/rooms.rs::mark_all_read`) marking all
  unread guild channels and threads read while excluding DMs.
- Discord page: `DiscordSettings` (`ui/settings.slint:1450`) with
  `sync-discord-reads`, `show-idle`, `hide-blocked`,
  `BlockedRow`, unlink. Account linking lives in `DiscordLinkPanel`
  (`ui/discord.slint`), used at `ui/settings.slint:1383`.
- Persistence: `Layout` (`src/ui.rs:1130`) is the whole local settings file.
  `LAYOUT = "layout.json"` (`src/ui.rs:1103`), stored under the data directory
  (`yapfast_core::default_directory`, `crates/yapfast-core/src/lib.rs:98`).
  `Layout::read` parses it and repairs custom themes; `Layout::write`
  (`src/ui.rs:1641`) serialises it. `LAYOUT_WRITE` is 1000 ms and
  `write_layout_soon` (`src/ui.rs:2919`) debounces rapid writes.
- Example: `on_hide_blocked_toggled` (`src/ui/callbacks.rs:2275`) writes the
  `Layout` field, saves, then dispatches `Action::HideBlocked` so
  `AppState::hide_blocked` (`crates/yapfast-core/src/application.rs:522`)
  re-renders. `show-hidden-channels`, `sync-discord-reads`, `show-idle` follow
  the same pattern (`src/ui/callbacks.rs:1848`, `:2285`, `:2295`).
- Settings that only affect drawing are re-applied by `src/ui/refresh.rs`
  (for example `set_show_hidden_channels` at `:784`).

## 2. Theme

- Files: `ui/theme.slint`, `src/ui/theme.rs`, `src/ui/appearance.rs`,
  `src/icon.rs`, `src/tray.rs`, `ui/yapfast/window-bar.slint`, `ui/settings.slint`,
  `docs/themes.md`, `docs/yapfast-ui.md`.
- `export global Theme` and `export global ThemeStyle` in `ui/theme.slint`
  define colours and scalar geometry tokens (`font-family`, `panel-radius`,
  `card-radius`, `button-radius`, `input-radius`, `panel-gap`, `window-pad`,
  `border-width`, `panel-border-width`, `rail-radius`, `server-tile-radius`,
  `avatar-radius-ratio` (kept at `0.5` across all `UI_THEMES`), `activity-radius`,
  `button-style`, `nav-indicator-style`, `show-dividers`, `compact-density`,
  `flat-surfaces`, `footer-height`, `footer-pad`, `rail-full-height`, `night-chrome`,
  `scrollbar-width`, `subtle-control-borders`, `separate-chat-header`,
  `header-height`, `full-width-header`, `rail-cards`, `square-scrollbars`,
  `focus-only-input-borders`, `mac-window-controls`, `spotify-dock`,
  `server-accent-ring`, `server-tile-border`, `fluent-elevation`, `accent-headings`,
  `github-headers`, `message-dividers`, `flat-monolith`). Scrollbars use slim `4 px`
  thumbs by default (`accent-headings` violet tinting; `square-scrollbars` uses flush
  `12 px` square grey bars).
  Rail/folder hover `Accent Sweep` bars are skipped when `server-tile-border` or
  `server-accent-ring` is active; `Dark+` uses `#1b1b1d`/`#18181b` grounds with
  lighter `#2c2b2f` content-sized author-group message islands (`message-cards: true`,
  `message-inset: 12 px`, `message-group-gap: 10 px`, outer perimeter `1 px` borders),
  recessed matte embeds/code/files, `#bb86fc`/`#cdaef3` pink-lavender labels
  (`accent-headings`), subtle control borders (`subtle-control-borders`), and aligned
  `56 px` floating footer (`footer-pad: 8 px`); `DiscordNight` pairs `#111111` chat,
  matching `#161616` left sidebar + right `MemberPanel`, seamless `#1b1b1b`
  rail/`VoiceDock`/account/`composer` (`night-chrome` + `flat-monolith`, borderless
  panels), a warm yellow-amber `#f5c542` accent (`#141208` `on-accent`, `#f8cf5d`
  links), centered role headings with full-width underlines, and a compact
  `4 px` `Theme.sidebar` `ProfileCard` + matte `AccountPopover` with centered header,
  `2 px` left-barred `ROLE` chips, `NOTE`, flush `Theme.sunken` bottom message bar,
  and a liquid gliding left-edge accent indicator (`LiquidAccentBar` in
  `ui/rail.slint`, wired across `RoomList`, `SettingsNavigation`, and
  `SettingsFrame`) active strictly when `ThemeStyle.flat-monolith &&
  Looks.better-animations && Looks.moving` (preserving the static `voice-connected`
  bar and snapping on server/filter switches);
  `Midnight` uses inverted slate hierarchy (`#14161d` dark panels over `#1e212b` `12 px`
  gaps/inputs) with zero panel/control/divider borders (`border-width: 0`,
  `panel-border-width: 0`, `show-dividers: false`), `separate-chat-header`, standard
  aligned channel rows (no left selection dot), and `focus-only-input-borders`,
  with an inset composer and a muted teal default folder colour; `System24` uses
  non-overlapping `18 px` embedded `TuiHeaderBar` ribbons (`[SERVERS]`, `[CHANNELS]`,
  `[MEMBERS]`, `[CHAT]`, `[+]`), inline `>_` terminal composer prompt, unified
  `Inter Variable` body/Cyrillic typography with `"Consolas"` restricted to TUI
  headers/headings, softened glare-free emerald `#58b88a` palette,
  and a signature mini-preview (`style-kind: 5`); and `spotify-dock` docks a
  full-width `104 px` bottom bar (`Theme.rail` with `Theme.edge` seam) + `VoiceDock`
  with an optically centered `play.svg` inside the `60×60 px` music-only SMTC player
  (`MediaPlayer` + `SmtcController` in `crates/yapfast-core/src/activity/windows_smtc.rs` +
  `src/ui/games.rs`) opposite a centered `50 px` pill composer (`25 px` radius),
  collapsing the right composer reserve and expanding `StageView`/`MemberPanel` down on
  non-composer views cleanly with `Looks.better-animations` (`180 ms` / `0 ms` snap).
  The sidebar and workspace have separate `60 px` headers (`Theme.raised`), and the
  right header joins chat and dock (`full-width-header`) carrying a `46 px`
  `spotify-profile-pill` (`Theme.chat`), splitting `ServerRail` into `Theme.panel` cards
  (`rail-cards`) with opaque `Theme.hover` / `Theme.line` folder surfaces, `square-scrollbars`,
  and `focus-only-input-borders`. Across all non-TUI themes, category and member headings
  render in natural case using bundled `Inter Variable` (`12 px`, weight `600`).
- Custom UI themes vs palettes: `UI_THEMES` (`[UiTheme; 6]`: `default`,
  `dark-plus`, `discord-night`, `spotify-discord`, `midnight`, `system24`) store structural styles in `Layout.ui_theme`
  (migrating legacy `layout.json` files automatically, including retired layouts ->
  `"default"` / `"bonfire"`) independently of `BUILT_IN` / `custom_themes` colour palettes in
  `Layout.theme`, rendered by signature mini-previews in `UiThemeTile`
  (`style-kind: 0..=5`). All signature chrome reads `Theme.*` tokens (except Midnight's
  3 macOS window traffic-light dots) so palette changes recolor any custom UI theme intact.
- Live Windows icons (`src/icon.rs`, `src/tray.rs`): `reapply_window_icon`
  applies both `SendMessageW(WM_SETICON)` and `SetClassLongPtrW` (`DestroyIcon`
  cleanup on replace); `preview_theme` updates only in-memory window/tray icons
  during live colour edits, while `apply_theme` writes 5-size `v2-*.ico`
  (`16/32/48/64/256`) for `.lnk` shortcuts, prunes old `.ico` files on successful
  refresh, and calls `SHChangeNotify`; `WindowBar` renders themed `logo.svg`.
- Picker: `UiThemeTile` and `ThemeTile` in `ui/settings.slint`; `src/ui/appearance.rs`
  persists `Layout.ui_theme`, `Layout.theme`, and `Layout.custom_themes`.

## 3. i18n status

- Status: runtime English (`"en"`) / Russian (`"ru"`) localisation is built
  without Slint `gettext` bundles.
  - Core/formatting: `yapfast_core::clock::{Language, set_language, language, tr}`
    stores the process-wide active `AtomicU8` (`LANGUAGE`, defaulting to
    `English`), localizes relative/calendar timestamps, notices, activity
    headings, member status notes, and `application.rs` / `chat.rs` /
    `discord_text.rs` / `discord.rs` / `voice.rs` user-facing strings.
  - UI layer: `ui/theme.slint` exports global `I18n` (`in-out property <bool> ru`,
    `t(en, ru)`, and `plural(count, en-one, en-many, ru-one, ru-few, ru-many)`),
    bound in `ui/yapfast.slint` (`Layout.language: Option<String>` in
    `src/ui.rs`, persisted on save via `src/ui/callbacks.rs`). `src/ui/i18n.rs`
    and `src/ui/messages.rs` / `src/ui/server_settings.rs` / `src/ui/refresh.rs`
    handle Russian plural rules and audit-action translations.
  - Live switching: toggling `LANGUAGE` (`English` / `Русский`) in
    `AppearanceSettings` updates `I18n.ru`, `clock::LANGUAGE`, `ui_themes` cards,
    and the window title immediately without restarting.
  - Plugins title invariant: all 10 top-level toggle titles in `PluginsSettings`
    (`ui/settings.slint`) remain strictly in English (`Better Animations`,
    `Read All Notifications Button`, `Role colours everywhere`, `Message logger`,
    `Show Hidden Channels`, `Don't Show When You're Typing`, `Custom Activity`,
    `Server Member Count`, `Extended Volume`, `Fake Deafen`) while section headings,
    sub-controls, and descriptions localize to RU/EN.
- Pinned Slint compiler support (`with_bundled_translations`) in
  `crates/yapfast-ui/build.rs` and `vendor/i-slint-core/translations.rs` remains
  unused.

## 4. Friends, requests, profiles

- Files: `ui/friends.slint`, `src/ui/refresh.rs`, `src/ui/callbacks.rs`,
  `crates/yapfast-core/src/application.rs`,
  `crates/yapfast-core/src/application/profiles.rs`,
  `crates/yapfast-core/src/application/members.rs`, `docs/discord/people.md`.
- `RequestRow` (`ui/friends.slint:7`) carries `id`, `name`, `friend` (0 none,
  1 incoming, 2 sent), `room`, `message`, `unread`; `RequestItem` (`:81`) has
  accept/remove/open. `FriendItem` (`:165`) has message/open-voice/context
  menu; `FriendsScreen` (`:236`), `RequestsScreen` (`:326`).
- Rows are built in `src/ui/refresh.rs`: incoming/sent/spam models
  (`:887-889`) and friend rows around `:872`; data comes from
  `AppState::friend_requests` (`crates/yapfast-core/src/application.rs:478`)
  and `state.friends`.
- Profile opening: `on_show_friend_profile` (`src/ui/callbacks.rs:1081`)
  dispatches `Action::ShowFriendProfile` (`application.rs:2161`) and
  `Action::ShowProfile` (`:2149`); both reach
  `Application::show_profile` (`crates/yapfast-core/src/application/profiles.rs:8`).
  `Action::ShowDmProfile` opens the DM's profile panel.
- `ProfileCard` (`ui/people.slint`) and `AccountPopover` (`ui/yapfast/account-popover.slint`)
  display profile badges in a 2x7 wrapped grid (up to 14 badges before a `+N`
  expand toggle, gating unshown items with `if index < badge-grid.shown:`).
- A friend request has no profile popup today: clicking opens the request
  conversation/DM (`open`), not the person card.

## 5. Message search

- Files: `crates/yapfast-discord/src/search.rs`, `crates/yapfast-core/src/application.rs`,
  `crates/yapfast-discord/src/service.rs`, `ui/header.slint`,
  `testing/fake_discord.ts`, `docs/discord/messages.md`.
- Query parser: `search::Query` with `content`, `from`, `mentions`, `in`,
  `has`, `min_id`/`max_id` (from `after`/`before`/`during`), `pinned`;
  `Query::parse`; `HAS` lists link, embed, poll, file, video, image, sound,
  sticker, forward (wire name `snapshot`). It becomes
  `GET /guilds/{id}/messages/search` or
  `GET /channels/{id}/messages/search` (`search.rs` module docs).
- Core state: `Search` (`application.rs:254`) with `place`, `query`, `total`,
  `results: Vec<chat::SearchHit>`, `next`, `loading`, `error`;
  `search_place` (`:1323`), `search_shown` (`:1332`), actions `SearchHere`,
  `SearchForward` (`:1520`) and `SearchSwitcher` (`:1527`).
- UI: `FoundRow` (`ui/header.slint:9`), search box `HeaderSearch` (`:65`),
  results `SearchPanel` (`:609`, including the "Search here" action that re-runs
  the saved query and bindings in the current room/server); message rows use the
  same `FoundRow`.
- Fake: `testing/fake_discord.ts:110` documents per-channel and per-server
  search, 25 at a time, with content, `has`, `min_id`, `max_id`, `pinned`;
  `searchFilter` (`:1696`) implements it. `HeaderSearch` (`ui/header.slint`)
  provides a `SearchFilterDropdown` (`src/ui/search.rs`), `"Jump to"`, and
  `"Search here"`, though inline tokenized filter pills and Russian filter
  aliases are not implemented yet.
- UNVERIFIED in this session: UI search interaction; the service tests cover
  search against the fake.

## 6. Composer mention suggestions

- Files: `ui/composer.slint`, `src/ui/refresh.rs`,
  `crates/yapfast-core/src/application.rs`, `ui/controls.slint`.
- Action: `Action::MentionQuery(Option<(char, String)>)`
  (`crates/yapfast-core/src/application.rs:1469`); dispatch `:3087` calls
  `Application::mention_query`.
- Rows: `MentionRow` (`ui/composer.slint:214`) with name, avatar, role colour,
  group/role/channel flags, sigil, voice flag, detail and heading;
  `SuggestionFrame` (`:232`), `MentionList` (`:243`), emoji suggestions
  (`:287`), request bar (`:320`).
- Refresh: `state.mention_suggestions()` -> `MentionRow` model
  (`src/ui/refresh.rs:3589`); headings are MEMBERS, ROLES, CHANNELS; colour
  comes from `candidate.color`. The same frame is reusable for search filter
  suggestions, but it is currently sized and keyed for the composer.

## 7. Voice channels, participant rows, menus, permissions

- Files: `ui/rail.slint`, `ui/voice.slint`, `ui/people.slint`,
  `src/ui/menus.rs`, `src/ui/callbacks.rs`,
  `crates/yapfast-core/src/application/members.rs`,
  `crates/yapfast-core/src/application/server.rs`,
  `crates/yapfast-discord/src/ready.rs`,
  `crates/yapfast-discord/src/service.rs`.
- Channel tree: `RoomRow`/`ChannelRow`/`StatusDot` in `ui/rail.slint`; voice
  channels list their people under the row (`channel.voice`/`voice-people`);
  a row is draggable for channel reordering (`draggable`, `start-drag`,
  `dragged`, `dropped`, `ui/rail.slint:435-523`). That is row reordering,
  not moving people: no voice-person drag exists.
- Participant rows: `PersonRow` struct (`ui/voice.slint:6`),
  `ParticipantGrid` (`:742`), `VoiceDock` (`:334`),
  `CallControls` (`:989`, including the Discord-only experimental Fake Deafen
  toggle between Mute and Deafen when enabled in Plugins settings), `IncomingCall`
  (`:1069`), `StreamPip` (`:581`).
  Voices also appear in the rail and in `ui/people.slint`.
- Menus & channel creation: `src/ui/menus.rs::menu` (`:78`), `voice_target`,
  `move_rows`, `choose`; `Application::category_choices` and `new_channel`
  (`crates/yapfast-core/src/application/places.rs`), `service.rs::create_channel`
  (omitting empty `permission_overwrites` and pushing `Request::PutChannel`
  immediately), `RoomList` empty-area right-click (`open-empty-menu`), and
  `Application::person_choices` / `voice_person_choices` (`members.rs`).
- Permissions: core `Application::may` (`application/server.rs:121`),
  `may_in_server` (`:160`), `outranks` (`:172`), `may_grant` (`:193`);
  Discord `server_permissions` (`ready.rs:1046`),
  `channel_permissions` (`:1069`), `outranks` (`:1155`), `may_grant`
  (`:1173`), plus `KICK_MEMBERS`/`BAN_MEMBERS`/`MOVE_MEMBERS` constants.
- Existing actions: `MemberChange` (`crates/yapfast-core/src/chat.rs:3619`)
  with move/kick/ban/timeout/nickname; service `move_member`, `kick`, `ban`
  (`crates/yapfast-discord/src/service.rs:2339`, `:2345`, `:2350`).
  A member move is `PATCH /guilds/{id}/members/{user}` with
  `{"channel_id": ...}`.

## 8. Message rows, author colour, role data

- Files: `ui/messages.slint`, `src/ui/messages.rs`, `src/ui/refresh.rs`,
  `crates/yapfast-core/src/chat.rs`, `ui/controls.slint`.
- The native ListView retains measured heights in `vendor/i-slint-core/model/repeater.rs`. It uses
  measured prefixes for the scrollbar and remeasures changed rows while
  retaining the existing history anchor and jump behavior.
- Navigation labels keep Unicode for platform font fallback. `src/emoji_font.rs`
  gives Segoe UI Emoji priority on Windows while `src/emoji_text.rs`
  maps message content to the bundled Twemoji private-use glyphs.
- `MessageRow` (`ui/messages.slint:732`) includes `author`, `sender`,
  `color`/`has-color`, `name-style`, `bot`, `tag`, reply fields, and
  `author-styled`/`time-styled` for selectable text. The name is drawn with
  the role colour at `:2453` (and styled at `:2461`/`:2465`).
- `src/ui/messages.rs::row` (around `:687`) sets
  `color: role_color(message.color)`,
  `has_color: message.color.is_some()`, and the name style. The core fills
  `ChatMessage.color` from the highest coloured Discord role.
- Member data: `ChatMember` (`crates/yapfast-core/src/chat.rs:1033`) has
  `color` (highest coloured role, `:1061`), `roles: Arc<[String]>` (`:1068`),
  `role_icon`, and profile `roles: Vec<ProfileRole>` (`:861`).
- Role colour is one flat colour: the highest coloured role's, as
  `ChatMember.color` and `Server::color` give it; gradients and every role's
  chips are still not modelled. The per-device "Role colours everywhere"
  switch in `DiscordSettings` (`Layout::role_colors_everywhere`) turns those
  names' colours on across server contexts: messages, notices, replies,
  member and role-member lists, mentions and the composer, search, threads,
  forums, voice, the Activity panel and profile cards opened in a server. It
  is off by default, then names keep their theme colours. Role badges, role
  management, permission screens and DM or global-friend lists stay as they
  are.

## 9. Gateway message delete/update/bulk delete

- Files: `crates/yapfast-discord/src/event.rs`,
  `crates/yapfast-discord/src/service/live.rs`,
  `crates/yapfast-discord/src/service/tracker.rs`,
  `crates/yapfast-core/src/discord_text/open_channel.rs`,
  `crates/yapfast-core/src/application.rs`.
- Event names: `events!` (`event.rs:5`) defines `MessageCreate`,
  `MessageUpdate`, `MessageDelete`, `MessageDeleteBulk`; the parse test is
  `event.rs:150`.
- Handlers: `live.rs` around `:130-160` maps create/update to
  `Live::Created`/`Live::Updated`, delete to `Live::Deleted { channel, id }`,
  and bulk delete to one `Live::Deleted` per id. `tracker.rs` learns names
  from message events (`:791`) and guild messages (`:612`).
- Core: `Live::Deleted` updates the open channel in
  `crates/yapfast-core/src/discord_text/open_channel.rs:1958`;
  `Live::Updated` at `:1925`; `Live::Created` at `:638`; the deleted branch
  in the event loop is `:604`. `Application::apply`/`apply_event` are
  `application.rs:2712` and `:3832`.

## 10. Activities, presence, pictures

- Files: `crates/yapfast-discord/src/activity.rs`,
  `crates/yapfast-discord/src/member_list.rs`,
  `crates/yapfast-discord/src/activity_feed.rs`,
  `crates/yapfast-core/src/chat.rs`, `crates/yapfast-core/src/application.rs`,
  `ui/people.slint`, `ui/friends.slint`, `ui/controls.slint`.
- Parsing: `Activity` (`activity.rs:35`) with `Kind::{Playing, Streaming,
  Listening, Watching, Competing, Hang}`, `name`, `details`, `state`,
  `party`, `application_id`, `start`/`end` (Unix ms), large/small images and
  texts, `url`, `link`, `emoji`; `activities` (`:148`) / `activity` (`:158`).
  `Activity::line`, `spotify`, `heading`; `Subline`/`subline` for the compact
  member-list line. `member_list::activity` (`member_list.rs:400`) produces
  the one-line text.
- Core: `chat::Presence` (`chat.rs:1108`) = Online/Mobile/Idle/DND/Offline;
  `ChatMember.presence` (`:1059`); `FeedEntry`/`FeedPerson` aliases
  (`chat.rs:42`) and `AppState.activity_feed`/`activity_people`
  (`application.rs:527-529`); events `ActivityFeed`/`ActivityFeedDue`
  (`chat.rs:3788`).
- UI: `MemberActivityRow` and the Activity panel (`ui/people.slint:85`,
  `:100`), `ActivityRow` (`:349`), `ActivityClock` (`:367`), `ActivityCard`
  (`:669`) styled 1:1 with Discord (rounded `Theme.raised` card, sentence-case
  heading such as `Listening to SoundCloud` / `Слушает SoundCloud`, `60×60`
  `8px`-rounded cover, inline `[mm:ss] ━━━ [mm:ss]` progress bar inside the right
  column when playing, and `Paused on m:ss` / `На паузе m:ss` + green music note
  + green monospace timestamp when paused for both own and other users' profiles;
  never renders an `"UPDATE PENDING"` placeholder card); profile Activity
  tab (`:1140`); friend rows show an activity line (`ui/friends.slint:220`).
  Own activity dispatch (`windows_smtc.rs`, `own_activity.rs`, `gateway.rs`,
  `service/session.rs`, `src/ui/games.rs`) sends track changes, pauses, and
  seeks immediately on free `OP 3` slots (40 ms SMTC gap, 45 ms artwork
  coalesce, 0 ms single-click seek / 120 ms scrub coalesce, 45 ms/55 ms
  RPC-SMTC handoff) while exposing `PresencePreview.rate_limited` strictly during
  5/20 s bursts.
- Pictures & memory bounds: `PictureStore` global (`ui/controls.slint`) wired
  to `src/ui/pictures.rs` (`Previews` 3 MiB cap, `MAX_GLOBAL_CURSORS = 8` cross-animation
  decoder budget, `sweep_now()` on room switch, focus loss, and window detach),
  `Application::trim_offscreen_pictures_inner` (`KEPT_PICTURE_BYTES = 10 MiB`,
  `ROOM_SWITCH_TRIM_BYTES = 1 MiB`, `LARGE_BANNER_TRIM_BYTES = 4 MiB`,
  `MAX_OFFSCREEN_EMOJI = 64` / 2 MiB off-screen custom emoji cap, `shrink_to_fit()`
  on over-allocated picture tables, and `activity_panel_pictures` +
  `small_picture`-normalized activity thumbnail retention in `application.rs`),
  `PREVIEW_CACHE_BYTES = 4 MiB` (`discord_text/channels.rs`),
  `opt-level = "s"` on `yapfast-ui` across profiles (shrinking resident code/RELRO
  without touching media/Go Live crates), bounded Tokio blocking pool
  (`max_blocking_threads(4)`, 5 s keep-alive in `runtime.rs`), `LazyIcon` on-demand
  SVG parsing in `src/ui.rs`, lazy zero-copy `DisplayName-*` font registration in
  `src/ui/name_style.rs`, active-call guard on `schedule_idle_trim`,
  `vendor/i-slint-renderer-skia` caps (`16 MiB` global resource cache, `6 MiB` font
  cache, `28 MiB` Ganesh `DirectContext` cache, 15s throttled `ScratchResourcesOnly`
  cleanup, synchronous `Window::purge_caches()` clearing Slint `image_cache`/
  `layer_cache`/`path_cache`/`box_shadow_cache`/`text_layout_cache`/`partial_rendering_state`/
  `FONT_CACHE`/`IMAGE_CACHE`, WGPU `DirectContext` + `device.poll`, and `skia_safe::graphics::purge_all_caches()`
  alongside `drop_window`), `emoji_animation::Animations::sync` stopping repeating timers
  when `!playing && decoding.is_empty()`, `src/ui/visibility.rs` 4 s debounced Windows 11
  minimized/occluded low-memory mode (polling `OCCLUSION_POLL_INTERVAL = 2s` only while
  unfocused+visible+unminimized, backing off to `OCCLUSION_LOW_MEMORY_POLL_INTERVAL = 5s`
  in `Phase::LowMemory`, and stopping completely when focused or minimized) pausing
  `Motion.surface-paused`/UI clocks without hiding taskbar or `Alt+Tab` presence,
  `ui/voice.slint` gating `CallLinkCard` measure timers on `!Motion.surface-paused`,
  `MediaHeapState.settings_open` idle release, `MAX_PRESENCE_CACHE = 512`
  (`yapfast-discord/src/service.rs`), and `KEPT_NAMES = 64` (`catalog.rs`).
- Timeline jump & Appearance polish: `ui/yapfast.slint` `start-jump-glide` skips
  coarse `estimate-jump` for already-visible rows, performs a single smooth 210 ms
  ease-out-cubic glide timed by `animation-tick()` (0 ms snap when Reduced Motion
  or Better Animations is off, `<= 2 px` deadzone, immediate cancel on manual
  scroll); `AppearanceSettings` removes the redundant "Open Marketplace" button
  under Installed and aligns `Export JSON` height with `Save` and `Cancel`;
  `SoundSet::Discord` (index 6 in `crates/yapfast-core/src/sounds.rs`) adds a
  built-in DSP-synthesized Discord sound set across all 12 events.
- Activity Priority UI (`src/ui/games.rs`, `ui/settings.slint`): `DetectedAppRow`
  with `32x32` rounded icons (cached Win32 `.exe` icons from `game_detection.rs`),
  omitted redundant `GAME`/path metadata, and voice-participant-style DnD.

## 11. Go Live and watching streams

- Files: `crates/yapfast-discord/src/stream.rs`,
  `crates/yapfast-discord/src/stream_connection.rs`,
  `crates/yapfast-core/src/stream_worker.rs`,
  `crates/yapfast-core/src/playback.rs`,
  `crates/yapfast-core/src/video_player.rs`,
  `crates/yapfast-core/src/application.rs`, `ui/voice.slint`,
  `docs/discord/go-live.md`.
- Key: `stream::key(guild, channel, user)`, `stream::parse`, and
  `StreamServer` (`stream.rs:13-35`). The worker is a child process:
  `Job` (`stream_worker.rs:76`), `Worker::share` (`:1417`),
  `glance` (`:1444`), `watch` (`:1458`), `play` (`:1481`), `run` (`:357`).
  Frames go through shared `Frames`; `crates/yapfast-core/src/picture.rs`
  (`I420::scale_into` / `yapfast_i420_scale` backed by `native/picture.c`) and
  `stream_worker.rs` reuse persistent `I420Buffer` allocations across captures
  and preview/share scaling instead of per-frame heap reallocations. Preview/watch
  sizes are constants in `stream_worker.rs`.
- Watch resilience & StreamPip: `discord_voice.rs` implements capped backoff
  auto-reconnect for `Watch` (with worker generation IDs, 5 s broadcaster-absent
  grace, and `GatewayGrace` surviving 30 s transient outages/session moves via
  isolated `Discord::voice_live`), 60 s healthy budget reset and
  keyframe/keepalive hardening for `Share`, and `Action::GoToCall` clears
  `voice_chat = false` so `StreamPip` always restores the call stage.
  `stream_worker::watch` escalates frozen video (timed via `stall_started_at`,
  respecting `Control::StreamPaused`) across 3 s (`PLI`+`FIR`), 6 s
  (`reset_video_pipeline`), and 12 s (`ReconnectWatch`); `voice_connection.rs`
  enforces `op 6 HEARTBEAT_ACK` / `IO_TIMEOUT` write deadlines and ignores
  transient `WSAECONNRESET` UDP errors, while `stream_connection.rs` and
  `dave.rs` recover DAVE epoch transitions, persistent decrypt failures, and
  audio-only video blackouts. `StreamOpenings` isolates per-stream deadlines and
  `Tracker` keeps `voice` states on `GuildDelete { unavailable: true }`.
- Activity Priority & Custom Activity: `yapfast_core::activity::ActivityManager`
  supports unified `priority_order`, `CustomActivity` (`Playing`, `Listening`,
  `Watching`, `Competing`, `Streaming`), and `own_activity::CustomPresence` in
  `service/session.rs`, wired via `ui/icons/grip-vertical.svg` and
  `Settings -> Plugins / Game activity`.
- UI & Watching streams: `StreamPip` (`ui/voice.slint:581`) renders the
  picture-in-picture stream tile, and `AppState` / `ui/voice.slint` supports
  multi-stream watching across concurrent calls/watch slots (`ParticipantGrid`,
  `CallControls`, `ViewerStack`, and `discord_voice` watch mixing), plus
  zero-copy D3D11 Go Live capture and `AMF`/GPU encode (`StreamOpenings` and
  `GatewayGrace` recovery).
- Stage 1 hardening (`v0.5.0-modified+`):
  - `ui/sign-in.slint`: responsive card spacing/padding under `840px` and
    fixed right-column width bounds (`220px..320px`, `horizontal-stretch: 0`)
    so the preview action button never overflows in EN or RU.
  - Official Discord notices, send refusals, safety banner, and moderator
    timeout clock: `crates/yapfast-discord/src/safety.rs`, `message.rs`
    (`OFFICIAL_DISCORD_ID`, `AUTO_MODERATION_ACTION`), `embed.rs` (safety
    embeds), `components.rs` (`LABEL = 18`, recursive `CONTAINER`), `api.rs`
    (`403`/`40004`/`40002`/`200000`/`20016`, `safety_hub`),
    `discord_text/open_channel.rs` (`Event::SendRefused`, `shown_timeout`),
    `ui/yapfast.slint` (`account-restriction` banner and `composer-error` strip),
    and `ui/messages.slint` (`author-timed-out` clock icon).
- Stage 2 fork upgrades:
  - **Multi-account switching**: `crates/yapfast-discord/src/token.rs`
    (`SavedAccount`, `discord-token:<id>`, legacy migration, atomic index),
    `crates/yapfast-discord/src/cache.rs` (`set_account`, isolated
    `<root>/discord-accounts/<id>/`), `crates/yapfast-core/src/chat.rs`
    (`SwitchAccount`/`RemoveAccount` with `discord_gen` isolation &
    `leave_discord_voice`), `application/discord_account.rs`
    (`discord_switched`), `ui/yapfast/account-popover.slint`
    (`AccountSwitcherFlyout`), and `ui/dialogs.slint` (`ManageAccountsDialog`).
    `discord_link.rs` hands verified credentials to the current application
    link attempt. `store_linked_account` writes them with an optional active
    pointer update. Adding an account from an active session leaves that
    session selected. Explicit switching checks the saved credentials
    before publishing the new active account. `SavedAccount::avatar_url` is
    shared by the two account lists and accepts legacy hashes and CDN URLs.
  - **Custom icons & Windows taskbar badge**: `src/icon.rs` (`IconChoice`,
    `IconSource`, `import_custom_icon`, `compose_taskbar_badge`,
    `set_unread_badge`, `cleanup_window_icons`), `src/tray.rs` (`set_icon_source`,
    custom unread dot), `src/notify.rs` (`set_icon_source`),
    `src/ui/shell.rs` (`unread_badge_count`, `Drop` cleanup),
    `ui/settings.slint` (`AppearanceSettings`), and `ui/yapfast/window-bar.slint`.
  - **Enhanced GitHub Releases auto-updater (`whyfoboss/yapfast-modified`)**:
    `crates/yapfast-discord/src/updater.rs` (`DownloadProgress`,
    `DownloadCancelled`, `TempFileGuard`, `download_with_progress`),
    `src/ui/updater.rs` (progress text/fraction, mid-stream cancel, `Skip this
    version`, `View release`, `Copy version`, 6-hour `periodic_timer`, single
    desktop notification per version opening About), `ui/yapfast/settings-nav.slint`
    & `ui/settings.slint` (`AboutSettings` scrollable `WHAT'S NEW` & nav badge).
  - **Keybinds toggle & built-in shortcuts**: `src/keybinds.rs`
    (`Binding.enabled`, localized EN/RU `Action::description`), `src/zoom.rs`
    (`Modifiers` + `meta`), `src/shortcuts.rs` (layout-independent `KeyCode` +
    exact modifiers respecting `Custom Global Keybind > Focused Text Input >
    Built-in App Shortcut`), `ui/composer.slint` (Cyrillic `Ctrl+G/E`), and
    `ui/dialogs.slint` (`ShortcutsDialog` via `Ctrl+/`).
  - **Blocks A–D fork upgrades**:
    - **Taskbar unread badge & Reply media preview**: `src/icon.rs`
      (`compose_taskbar_badge` top-right circular badge with cutout gap, `1..9`,
      distinct `9+`), `Layout.taskbar_unread_badge` toggle in
      `NotificationSettings`, and reply attachment/sticker icon + fallback text
      (`reply_attachment_of_message` / `reply_attachment_fallback`).
    - **Chat performance & paginated Search**: `AppState::members_version`,
      `MembersShown` O(1) cache, in-place `AVATAR_SOURCES` updates,
      `flush_pictures()` (`24 ms` batch), `VisibleMessages` emoji-only fast
      path, `O(N)` Slint row visibility reporting, and native Discord-style
      paginated Search (`SEARCH_PAGE = 25`, direct offset jump `<= 9975`,
      5-page LRU cache stripping previews, race guard, 429 page preservation).
    - **Accessibility & sidebar/messages UX**: `AccessibilitySettings`
      (`id: 12`: `12..24 px` exact message font size, `50%..300%` scroll speed
      via `SCROLL_SPEED`, `Reduced Motion` + OS sync via `SPI_GETCLIENTAREAANIMATION`
      preserving saved `better_animations`/`moving_cosmetics`, autoplay policy),
      read-only channel Peek (`Alt`+hover, 220 ms debounce, 8-room 30 s TTL LRU
      cache via `DiscordCommand::PeekHistory` without `view`/`mark_read`,
      toggleable via `MessageSettings` and working on both channels and DMs),
      `Search DMs with the quick switcher` toggle + Quick Switcher DM/group
      participant search under `@`, `No Access` hidden channel screen with
      allowed roles (`hidden_channel_allowed_roles`), DM list `typing...`
      indicator, floating `New Unreads` / `New Mentions` pills, and
      middle-click mark read without triggering sidebar autoscroll.
    - **Media, voice, Go Live viewer & UI polish**: inline `AudioPlayer`
      for `.mp3/.ogg/.wav/.flac/.opus/.m4a` (`<= 50 MiB`, lazy `SOUND_ONLY`
      decode via `Playback::start`), `MicTest` local loopback in `VoiceSettings`
      (temporarily deafening active calls and restoring on stop), `400%`
      per-user voice volume (`volume::MAX_VOICE`) with transparent-knee
      `discord_audio::soft_clip`, Soundboard volume in call button right-click
      menu and `Soundboard` popover, voice channel `N / user_limit` pill,
      3-minute solo DM call auto-leave (`AppState::solo_dm_call` + `CallTimer`),
      Go Live viewer diagnostics (`WatchStats` via `Report::Watching`),
      `Hide server voice activity` in `DiscordSettings`, stable mini-profile
      `Message @name` input during async profile/member updates, read-only
      clickable `View Reactions` under timeout/read-only, and smooth
      `ImageViewer` wheel/double-click/drag zoom & pan (`1.0x..5.0x`).
    - **Stabilization, Media/RAM, Music RPC, DM/Group Call Redesign & UI Polish (Stages 1–5):**
      - **Stage 1 (Critical CPU, privacy & correctness):** Condvar-synchronized paused `AsyncStreamConverter` (`src/ui/callbacks.rs`) with 2s single-pass buffer reclamation; Windows SMTC `ModeDeadlines` + atomic single-lock `SoundCloudBridgeClient` (`crates/yapfast-core/src/activity/windows_smtc.rs`); immutable-destination voice recording with cancellation on room/account/logout/detach (`crates/yapfast-core/src/voice_recorder.rs`, `src/ui/callbacks.rs`, `src/ui/shell.rs`); Message Logger disk-cache exclusion (`crates/yapfast-discord/src/cache.rs`, `ChannelSaveGate`), incremental `total_bytes` eviction, `original_known` tracking, and cross-channel `LoggerInvalidation`.
      - **Stage 2 (Go Live, webcams, screen capture & RAM stability):** Safe simulcast SSRC switching via bounded `CandidatePool` (`crates/yapfast-discord/src/stream_connection.rs`); invisible camera demand release (`src/ui/shell.rs`, `src/ui/visibility.rs`); hidden-stream `WATCH_HIDDEN`/`HiddenI420` static-picture B restoration & Windows `DiscardVirtualMemory` downscale tail reclamation (`crates/yapfast-core/src/frames.rs`, `stream_worker.rs`); fair camera decode backlog & drain recovery (`crates/yapfast-core/src/discord_video.rs`); checked `Writer::write* -> Result<()>`, honest `WatchStats` + `StreamPhase` + expandable stream diagnostics pill (`ui/voice.slint`); `UpdateLayeredWindow` Win32 error handling (`src/ui/overlay.rs`), `I420::validate_raw_planes` (`picture.rs`, `decode.rs`), and `CaptureHealth` (`windows_capture.rs`); non-blocking `WorkerReaper` (`stream_worker.rs`); camera SSRC ownership wipe (`call_video.rs`); async settings camera preview honoring `Motion.surface-paused` & `HighResTimerGuard` attribution (`ui/yapfast.slint`, `src/ui.rs`); native `--profile measure` benchmark harness (`crates/yapfast-core/tests/media_measure.rs`).
      - **Stage 3 (Music RPC, SoundCloud & Windows SMTC):** `TrackIdentity` + monotonic `track_gen` stale-artwork guard, byte-bounded 4 MiB LRU `ArtworkCache`, bounded thumbnail retry (`[250ms, 700ms]`), and post-Next/Prev reconciliation (`windows_smtc.rs`); strict `presence_matches_expected` confirmation (`gateway.rs`), late-artwork guard (`discord.rs`), tightened external cover proxy retries (`service/session.rs`); separated local playback vs Discord confirmation status, preferred music player selector, keep-music-while-paused toggle, source indicator (`SMTC` / `RPC` / `SMTC + RPC`), missing-details hint, and expandable monotonic transition diagnostics (`src/ui/games.rs`, `ui/settings.slint`).
      - **Stage 4 (DM & Group Call Redesign):** `Stage.include_unwatched_streams` giving available remote streams dedicated tiles without auto-subscribing (`src/ui/tiles.rs`); banner-aware deeply resizable DM call & `CallInvite` stage with full-width `10px` resize handle and window-coord anchored drag (`ui/yapfast.slint`); fixed `StageTile` `action-group` bounds, `ParticipantGrid::clamp-scroll()` (`content-y`), 2+1 centered incomplete grid rows, voice-only circular avatars, floating 3-group `DmCallControls` (separate Stop Watching vs Disconnect, mic/speaker device menus, double-click fullscreen disambiguation), and `CallInvite` States A & B with `Action::WatchCallStream` join-and-auto-watch and `pending_camera` survival across confirmed voice switch (`ui/voice.slint`, `crates/yapfast-core/src/application/calls.rs`).
      - **Stage 5 (UI responsiveness, Search, Themes & Product Features):** Live vs committed overlay slider separation with zero per-drag disk writes/restyles (`ui/settings.slint`, `src/ui/callbacks.rs`); `AnimConfig.high-fps` elapsed-time jump timer + 5 independent animation category toggles (`anim_ui_menus`, `anim_avatars`, `anim_gifs`, `anim_emoji`, `anim_profile_effects`) wired to real decode/scheduling gates (`src/ui/pictures.rs`, `src/ui/emoji_animation.rs`); UTF-8/Cyrillic cursor-aware search filter suggestions (`src/ui/search.rs`), typed RU/EN `SearchHint` & success-only `pending_highlight` (`application/header.rs`), exact-offset search result highlight scrolling (`ui/header.slint`); non-blocking Theme Editor contrast summary (`src/ui/theme_pkg.rs`, `src/ui/appearance.rs`) & semantic `Theme.on-danger` / `Popup.shadow-*` cleanup; 4/4 `StreamLimitDialog` (`ui/dialogs.slint`); bounded `translate_pending` auto-translate queue + one-time `TranslateConsentDialog` (`application/translate.rs`, `src/ui/menus.rs`); default-OFF `export_include_logger` + streaming atomic Chat Export (`export.rs`); first-run Windows locale detection (`resolve_initial_language` / `GetUserDefaultUILanguage`); account-isolated `bookmarks/<account_key>.json` with conservative migration (`src/ui.rs`); expandable 1 Hz `AdvancedSettings` Resource Monitor active only while open & visible (`src/ui.rs`, `crates/yapfast-core/src/process_stats.rs`).

### Local music observations (Windows fork)

`rpc/proto.rs` measures accepted IPC metadata and the primary external resolver.
`RpcObservations` is scoped to the account API. It matches weak references to the
original activity passed through priority selection, not track names. The local
`Playing` snapshot carries these observations separately from gateway delivery
and session confirmation. `games.rs` only formats the expanded diagnostics for
an open panel. UI timestamps refer to property updates, not display scanout.

### Stream ownership and navigation (Windows fork)

- `src/ui/tiles.rs`, `src/ui/refresh.rs`, `ui/voice.slint` and `ui/yapfast.slint`:
  visibility comes from actual focus, viewport, PiP and detached surfaces.
  Multi-stream Grid can have a PiP owner without a global Stop/Replay target.
- `src/ui/callbacks.rs`: `Converters` belongs to the adapter, not to the main
  window. A single reader feeds the participant row, current stage/PiP image
  and popout. A change of presentation need not change the RTP subscription.
  `src/ui/popout.rs` handles detached wake and closing.
- `crates/yapfast-core/src/{frames,stream_worker}.rs`: `WATCH_DEFERRED` keeps
  the old shared-memory image out of circulation until a newer decoded hidden
  image has been published. `discord_video.rs` rejects superseded camera jobs.
  `crates/yapfast-discord/src/stream_connection.rs` probes a candidate off the
  receiver thread and commits the layer only after queue admission.
- `src/ui/monitor.rs` samples Windows process counters off the UI thread.
  `src/ui.rs` isolates legacy bookmarks without an owner in
  `bookmarks/unassigned.json`; channel access is not proof of ownership.
  The translation queue and its cancellation checks are in
  `crates/yapfast-core/src/application/translate.rs` and `src/ui.rs`.

## 12. Clipboard and the local store

- Files: `src/copy.rs`, `src/ui.rs`, `crates/yapfast-discord/src/cache.rs`,
  `crates/yapfast-discord/src/cookies.rs`,
  `crates/yapfast-core/src/lib.rs`, `docs/sessions.md`,
  `docs/discord/messages.md`.
- Clipboard: `copy::picture` (`src/copy.rs:10`) spawns a `copy-picture`
  thread; `copy` (`:23`) decodes with limits (8192x8192, 256 MiB) and writes
  RGBA to `arboard`; on Linux it waits to serve the image until another copy.
  `Effect::CopyPicture` calls it (`src/ui.rs:2688`). Plain-text copying is
  handled by Slint's selectable text, not by `src/copy.rs`.
- Data directory: `yapfast_core::default_directory` (`lib.rs:99`) uses
  `directories::ProjectDirs::from("io.github", "yapfast", "Yapfast")` and
  `data_local_dir()`; `--data-dir` overrides it (`src/main.rs:142`).
- Files: `layout.json` (all device settings, window placement, per-server
  channel, custom themes, pins, volumes); Discord cookies in
  `discord-cookies.json`; the Discord account snapshot in
  `discord-account.json` (`keep_discord_files`, `lib.rs:106`); Matrix SDK
  stores under the same root.
- Cache caps (`crates/yapfast-discord/src/cache.rs`): pictures 64 MiB
  (`:86`), previews 192 MiB (`:88`), GIFs 200 MiB (`:92`), channels 300
  (`:96`), 100 messages per channel (`:98`), profiles 500 (`:100`), kept
  people 20000 (`crates/yapfast-discord/src/message.rs:1297`). `prune` evicts
  by size/count.
- Message Logger: `MessageLogger` (`crates/yapfast-core/src/discord_text/logger.rs`)
  holds an in-memory log of deleted messages and previous edit versions when
  enabled via `Layout::message_logger`. Memory is bounded: max 500 global entries,
  100 per channel, 5 previous versions per message, 2,000 characters per version,
  and a 16 MiB global ceiling with oldest-first eviction. No message content is
  ever written to disk. The edit history sidebar (`ui/history.slint`, `EditHistoryPanel`)
  docks beside the timeline at 420px width via `Action::ViewEditHistory` /
  `Event::EditHistory` and closes on Escape or its close button. Clear Log
  (`Action::ClearMessageLog`) purges all retained records immediately. Deleted
  messages display body text in `Theme.danger-text` without extra deletion badges,
  and right-clicking offers "Hide this deleted message" (`Action::HideDeletedMessage`)
  and "Hide all deleted messages" (`Action::HideAllDeletedMessages`).
- Profile Editor: `ProfileEditorDialog` (`ui/server.slint`) provides a classic
  centered single-column modal (~600px wide) with banner, avatar overlay,
  display name and pronouns editing with pencil icons, compact Rich Presence /
  game activities directly beneath the username/pronouns, bio editing, member since,
  and a `264px` "Main Profile" customization column (`ProfileCustomize`) for
  advanced customization (nameplates, decorations, name styles, profile themes).
  Ordinary profile viewers (`ProfileCard` in `ui/people.slint` and
  `ui/server.slint`) display resolved `RECENT ACTIVITY` game icons via
  `ShowcasePicture`, backed by `Discord::recent_activity` batch lookup
  (`/applications/public` -> `/games`) and `Application::pictures_on_screen`
  retention (which also retains active server banners beside `header-box`
  `changed banner-url` requests).

## 13. Tests and the fake Discord

- Files: `testing/fake_discord.ts`, `testing/fake_discord_env.ts`,
  `crates/yapfast-discord/tests/fake_server.rs`,
  `crates/yapfast-discord/tests/fake_env.rs`,
  `crates/yapfast-core/src/discord_text/tests.rs`,
  `crates/yapfast-core/src/discord_voice/tests.rs`,
  `scripts/test-fake-discord`, `docs/discord/adding-a-feature.md`.
- `testing/fake_discord.ts` is a Bun HTTP/WebSocket server with seeded
  servers, DMs, calls, profiles and media. Its header documents routes and
  `/_control/...` endpoints; `searchFilter` (`:1696`) and the env loader
  (`fake_discord_env.ts`, needs `ffprobe`/`ffmpeg`) are examples to copy.
- Each test starts its own fake: `Fixture::open`/`start_with_games`
  (`fake_server.rs:1238`), whose child is `bun testing/fake_discord.ts`.
  `control`/`post_control` (`:788`, `:779`) drive `/_control`. Tests are
  `#[tokio::test]` + `#[ignore = "starts testing/fake_discord.ts with bun;
  run scripts/test-fake-discord"]`; `WAIT` is 10 s.
- `scripts/test-fake-discord [FILTER]` runs, in order: nextest
  `-p yapfast-discord --test fake_server`, ignored core
  `discord_text::tests`/`discord_voice::tests` against its own fake, then
  `fake_env` against `testing/envs/example.json`.
- Adding a route: give the fake the same Discord shape, add a control for
  anything a test must observe, add a service method/test, then the core
  action/event, then the UI.

- `src/ui/stream_return_tests.rs`: threaded Slint event loop, real async
  conversion, image markers and in-memory Skia snapshots. Run these tests
  individually; the backend is process-wide. The explicit timing and
  minimize/restore tests are separate from the ordinary pointer test.
- `testing/dual_stream.rs`, `testing/fake_dual_stream_server.ts` and
  `testing/dual_node.ts` drive loopback media tests. `YAPFAST_DUAL_NODE=1`
  selects the Node transport for that fixture only. For device-free worker
  tests build a matching disposable `--profile measure --no-default-features
  --features discord,yapfast-core/test-fixtures --bin yapfast` and point
  `YAPFAST_STREAM_WORKER` at it. Do not distribute this test binary. This
  setup is not the Bun Discord service fixture or a live Discord check.

## Build and verification notes (historical, not Windows acceptance)

- `cargo build --profile fast` in the dev shell: 6 m 24 s from a cold
  `target/` on this machine.
- `scripts/test-fake-discord`: all 61 service tests, 13 core tests and the
  env test pass, 31.82 s warm, when `ffmpeg` is on `PATH`; without it the env
  test aborts in `fake_discord_env.ts` at `ffprobe`.
- `scripts/check --fast`: all steps pass, 246.54 s on this checkout (fmt 1 s,
  doc links 0 s, clippy 150 s, tests 59 s, build 36 s, smoke 0 s).
- `scripts/ui-session` cannot start its private Weston display on this WSL2
  host: the headless GL renderer fails with "EGL surfaceless platform cannot
  be used". With a pixman Weston, Slint's winit backend still forces X11
  under WSL and fails without an X server. A working private check is Xvfb:
  `Xvfb :99`, fake Discord, `target/fast/yapfast --renderer software
  --data-dir /tmp/...`, then `xwd -root`. The resulting
  `.local/ui-session/shots/xvfb-proof.png` shows the real UI and fake data.
