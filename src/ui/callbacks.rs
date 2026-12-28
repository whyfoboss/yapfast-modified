//! What the window's callbacks do: most dispatch an action to the application.

use super::*;

use super::emoji_grid::{FETCH_ROWS, GRID_ROWS};

/// The rows either side of those shown that the picker makes ready: their
/// pictures are drawn and their custom emoji's fetched before a scroll brings
/// them into sight, so a row arrives as it draws and never fills in. A screen
/// either way, since the grid shows [`GRID_ROWS`] of them.
///
/// They're kept for as long as they're ready, and a row further off lets go of
/// its own: three screens of pictures are 5 MiB on a display of twice the
/// scale, against the 36 MiB the whole list would take.
const READY_ROWS: usize = GRID_ROWS;

/// The rows the picker makes ready, around those shown between `first` and
/// `last`: a scroll into them finds them drawn.
fn ready_rows(first: usize, last: usize) -> (usize, usize) {
    (
        first.saturating_sub(READY_ROWS),
        last.saturating_add(READY_ROWS),
    )
}

/// Fetches the pictures of the custom emoji in the rows [`FETCH_ROWS`] either
/// side of those shown between `first` and `last` that have none yet, those
/// this account may not use where it is looking too, as they show greyed. The
/// picker brings the rest as it scrolls them in, since a server list can hold
/// more emoji than fit in memory at once.
fn fetch_shown_pictures(adapter: &mut Adapter, window: &YapfastWindow, first: usize, last: usize) {
    let ids = custom_ids_to_fetch(&adapter.models.emoji_rows, first, last, FETCH_ROWS);
    request_custom_pictures(adapter, window, &ids);
}

/// Lets go of the custom emoji pictures of the rows further than [`FETCH_ROWS`]
/// from those shown between `first` and `last`: their cells', the copies kept
/// to make cells, the downloads not yet come, and the application's. So scrolling through every server's emoji holds a few
/// screens of them however far it goes, as Twemoji's do, and a row scrolled
/// back to asks for them again, from the disk cache.
fn let_go_of_far_emoji(adapter: &mut Adapter, window: &YapfastWindow, first: usize, last: usize) {
    let rows = &adapter.models.emoji_rows;
    let count = rows.row_count();
    if count == 0 || first >= count {
        return;
    }
    let (from, to) = (
        first.saturating_sub(FETCH_ROWS),
        last.saturating_add(FETCH_ROWS).min(count - 1),
    );
    let id = |key: &str| key.rsplit_once(':').map(|(_, id)| id.to_owned());
    // The ids near, and those the rail's buttons show.
    let mut near: HashSet<String> = HashSet::new();
    for index in from..=to {
        if let Some(row) = rows.row_data(index) {
            near.extend(row.cells.iter().filter_map(|cell| id(&cell.key)));
        }
    }
    near.extend(
        adapter
            .models
            .emoji_sections
            .iter()
            .filter_map(|section| id(&section.icon.key)),
    );
    if let Some((held_from, held_to)) = adapter.emoji_grid.custom_held {
        for index in held_from..=held_to.min(count - 1) {
            if (from..=to).contains(&index) {
                continue;
            }
            let Some(row) = rows.row_data(index) else {
                continue;
            };
            for cell_index in 0..row.cells.row_count() {
                let Some(cell) = row.cells.row_data(cell_index) else {
                    continue;
                };
                if cell.picture.size().width > 0
                    && id(&cell.key).is_some_and(|id| !near.contains(&id))
                {
                    row.cells.set_row_data(
                        cell_index,
                        EmojiCell {
                            picture: Default::default(),
                            ..cell
                        },
                    );
                }
            }
        }
    }
    adapter.emoji_grid.custom_held = Some((from, to));
    custom_emoji::forget_images_except(&near);
    adapter.emoji_grid.wanted.retain(|id, _| near.contains(id));
    // Pending downloads count too: on a fast scroll none may have completed
    // yet. Waiting for a decoded-picture threshold let obsolete requests pile
    // up, decoding what the picker had already scrolled past.
    let keep: Vec<String> = adapter
        .app
        .emoji_by_id(&near.iter().map(String::as_str).collect())
        .into_iter()
        .map(|emoji| emoji.picture)
        .collect();
    adapter.action(window, Action::KeepEmojiPictures(keep));
}

/// Makes the rows shown between `first` and `last` and those around them
/// ready: the custom emoji's pictures asked for three screens out, Twemoji's
/// drawn a screen out, the animations of those near decoded, and the grid
/// given what is in sight.
fn prepare_emoji_rows(adapter: &mut Adapter, window: &YapfastWindow, first: usize, last: usize) {
    let_go_of_far_emoji(adapter, window, first, last);
    fetch_shown_pictures(adapter, window, first, last);
    // Those already in memory, which no arrival brings, show now.
    adapter.show_arrived_emoji();
    let (from, to) = ready_rows(first, last);
    fill_shown_glyphs(window, adapter, from, to);
    want_shown_animations(adapter, window);
    adapter.publish_emoji_grid();
}

/// Decodes the animations of the custom emoji currently in the picker viewport.
/// Called again as pictures arrive: an animation decodes from its picture, so
/// one whose picture had not come yet when its row scrolled in starts then.
pub(super) fn want_shown_animations(adapter: &mut Adapter, window: &YapfastWindow) {
    let (first, last) = adapter.emoji_grid.shown;
    let rows = &adapter.models.emoji_rows;
    let count = rows.row_count();
    if count == 0 || first >= count {
        adapter
            .animations
            .also(std::iter::empty(), &adapter.app.state.pictures);
        adapter.run_emoji_animations(window);
        return;
    }
    let mut shown: HashSet<SharedString> = HashSet::new();
    for index in first..=last.min(count - 1) {
        if let Some(row) = rows.row_data(index) {
            shown.extend(
                row.cells
                    .iter()
                    .map(|cell| cell.key)
                    .filter(|key| key.contains(':')),
            );
        }
    }
    // An empty set replaces the previous picker rows too, so scrolling into
    // Unicode emoji stops work for the custom emoji left behind.
    // Only those shown are made, by their ids, rather than every server's
    // emoji at each scroll.
    let ids: HashSet<&str> = shown
        .iter()
        .filter_map(|key| key.rsplit_once(':').map(|(_, id)| id))
        .collect();
    let jobs: Vec<(String, Option<char>, String)> = adapter
        .app
        .emoji_by_id(&ids)
        .into_iter()
        .filter(|emoji| emoji.animated)
        .map(|emoji| {
            (
                emoji::custom_key(&emoji),
                custom_emoji::glyph(&emoji.id),
                emoji.picture,
            )
        })
        .collect();
    let pictures = &adapter.app.state.pictures;
    adapter.animations.also(jobs, pictures);
    // Picker actions and picture arrivals are deliberately quiet: they do
    // not cause a full refresh to start the decoder or restart its timer.
    adapter.run_emoji_animations(window);
}

/// The rail's own icons, which are unicode glyphs unless a server's icon or a
/// custom emoji's picture came: Twemoji's, as its grid draws them, at the 32px
/// the rail shows them.
fn fill_rail_glyphs(window: &YapfastWindow, adapter: &Adapter) {
    let scale = window.window().scale_factor();
    let rail = &adapter.models.emoji_rail;
    for index in 0..rail.row_count() {
        let Some(section) = rail.row_data(index) else {
            continue;
        };
        if section.glyph != SectionGlyph::None {
            continue;
        }
        let icon = section.icon;
        if icon.picture.size().width > 0 || icon.key.contains(':') || icon.glyph != icon.key {
            continue;
        }
        if let Some(image) = crate::twemoji::picture(&icon.glyph, emoji::RAIL_GLYPH, scale) {
            rail.set_row_data(
                index,
                RailSection {
                    icon: EmojiCell {
                        picture: image,
                        ..icon
                    },
                    ..section
                },
            );
        }
    }
}

/// The icons of the picker's sections that came since the rail and the grid
/// were built: a server's own, or, for one without, its first emoji's. The rail
/// and the headings draw them then, as the sticker picker's do; until then a
/// button is a quiet square.
pub(super) fn fill_picker_icons(adapter: &Adapter) {
    let rail = &adapter.models.emoji_rail;
    let rows = &adapter.models.emoji_rows;
    let sections = &adapter.models.emoji_sections;
    for index in 0..sections.row_count() {
        let Some(section) = sections.row_data(index) else {
            continue;
        };
        // Matches have no headings, and the rail keeps the sections it jumps
        // back to.
        let came = if section.icon_url.is_empty() {
            Some(section.icon.picture.clone()).filter(|picture| picture.size().width > 0)
        } else {
            adapter
                .app
                .state
                .pictures
                .get(section.icon_url.as_str())
                .map(|source| picture(source))
        };
        let Some(came) = came else {
            continue;
        };
        if let Some(button) = rail.row_data(index)
            && button.name == section.icon.name
            && button.icon.picture.size().width == 0
        {
            rail.set_row_data(
                index,
                RailSection {
                    icon: EmojiCell {
                        picture: came.clone(),
                        ..button.icon
                    },
                    ..button
                },
            );
        }
        let row = section.heading.max(0) as usize;
        if let Some(heading) = rows.row_data(row)
            && heading.heading == section.icon.name
            && heading.icon.size().width == 0
        {
            rows.set_row_data(
                row,
                EmojiRow {
                    icon: came,
                    ..heading
                },
            );
        }
    }
}

/// Asks for the pictures of the custom emoji with these ids, in their order,
/// ahead of those asked for before, and keeps them wanted until they come.
fn request_custom_pictures(adapter: &mut Adapter, window: &YapfastWindow, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut pictures: HashMap<String, String> = adapter
        .app
        .emoji_by_id(&ids.iter().map(String::as_str).collect())
        .into_iter()
        .map(|emoji| (emoji.id, emoji.picture))
        .collect();
    // Each is wanted until its picture comes, which then shows at once; see
    // `show_emoji_pictures`.
    let mut ordered = Vec::new();
    for id in ids {
        if let Some(url) = pictures.remove(id) {
            adapter.emoji_grid.wanted.insert(id.clone(), url.clone());
            ordered.push(url);
        }
    }
    if !ordered.is_empty() {
        adapter.action(window, Action::LoadPicturesFirst(ordered));
    }
}

/// Gives the picker's grid the emoji it shows between `first` and `last` rows a
/// picture each, Twemoji's, decoded once, so scrolling draws a bitmap.
fn fill_shown_glyphs(window: &YapfastWindow, adapter: &mut Adapter, first: usize, last: usize) {
    fill_rail_glyphs(window, adapter);
    fill_picker_icons(adapter);
    let scale = window.window().scale_factor();
    let_go_of_far_glyphs(adapter, first, last);
    let rows = &adapter.models.emoji_rows;
    let count = rows.row_count();
    if count == 0 || first >= count {
        return;
    }
    for index in first..=last.min(count - 1) {
        let Some(row) = rows.row_data(index) else {
            continue;
        };
        for cell_index in 0..row.cells.row_count() {
            let Some(cell) = row.cells.row_data(cell_index) else {
                continue;
            };
            // A custom emoji draws its own picture, and a cell whose glyph is a
            // name rather than an emoji has nothing to draw.
            if cell.picture.size().width > 0 || cell.key.contains(':') || cell.glyph != cell.key {
                continue;
            }
            // Twemoji's picture, as Discord's client draws emoji; the grid lists
            // only emoji Twemoji has one for.
            if let Some(image) = crate::twemoji::picture(&cell.glyph, emoji::GLYPH, scale) {
                row.cells.set_row_data(
                    cell_index,
                    EmojiCell {
                        picture: image,

                        usable: true,
                        ..cell
                    },
                );
            }
        }
    }
}

/// Takes the pictures [`fill_shown_glyphs`] gave back from the rows it did not
/// make ready: `first` and `last` are the rows it filled, and a row outside
/// them lets go of its own. It looks only at the rows that may hold one, so a
/// scroll costs what it moved past.
fn let_go_of_far_glyphs(adapter: &mut Adapter, first: usize, last: usize) {
    let (from, to) = adapter.emoji_rows_filled;
    let rows = &adapter.models.emoji_rows;
    let last = last.min(rows.row_count().saturating_sub(1));
    for index in from..=to.min(rows.row_count().saturating_sub(1)) {
        if (first..=last).contains(&index) {
            continue;
        }
        let Some(row) = rows.row_data(index) else {
            continue;
        };
        for cell_index in 0..row.cells.row_count() {
            let Some(cell) = row.cells.row_data(cell_index) else {
                continue;
            };
            // As in filling: a custom emoji's picture isn't this one's to take.
            if cell.picture.size().width > 0 && !cell.key.contains(':') && cell.glyph == cell.key {
                row.cells.set_row_data(
                    cell_index,
                    EmojiCell {
                        picture: Default::default(),
                        ..cell
                    },
                );
            }
        }
    }
    adapter.emoji_rows_filled = (first, last);
}

/// The ids of the custom emoji without a picture yet in the rows shown,
/// `first` to `last`, and `around` rows either side, nearest first: those
/// shown, then a row below and a row above in turn, as Discord's downloads go
/// a few at a time. The picker asks for these as it shows them.
pub(super) fn custom_ids_to_fetch(
    rows: &VecModel<EmojiRow>,
    first: usize,
    last: usize,
    around: usize,
) -> Vec<String> {
    let count = rows.row_count();
    if count == 0 || first >= count {
        return Vec::new();
    }
    let last = last.min(count - 1);
    let mut order: Vec<usize> = (first..=last).collect();
    for step in 1..=around {
        if last + step < count {
            order.push(last + step);
        }
        if let Some(above) = first.checked_sub(step) {
            order.push(above);
        }
    }
    let mut ids = Vec::new();
    for index in order {
        let Some(row) = rows.row_data(index) else {
            continue;
        };
        // A custom emoji's reaction key is `name:id`; a Unicode one is the
        // glyph itself.
        ids.extend(
            row.cells
                .iter()
                .filter(|cell| cell.picture.size().width == 0)
                .filter_map(|cell| Some(cell.key.rsplit_once(':')?.1.to_owned())),
        );
    }
    ids
}

thread_local! {
    /// The Discord account's favourite emoji, by picker key, which the
    /// picker's stars ask about as they draw.
    static EMOJI_FAVORITES: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::default();
}

/// The picker's stars, from the Discord account's favourites: `favorites`,
/// by picker key.
fn show_emoji_stars(window: &YapfastWindow, favorites: &[(String, bool)]) {
    EMOJI_FAVORITES.with_borrow_mut(|set| {
        set.clear();
        set.extend(favorites.iter().map(|(key, _)| key.clone()));
    });
    let global = window.global::<EmojiFavorites>();
    global.set_revision(global.get_revision().wrapping_add(1));
}

/// Gives the picker's grid the emoji `query` finds, `columns` to a row, and
/// fetches the pictures of the custom emoji it shows.
fn show_emoji(adapter: &Rc<RefCell<Adapter>>, window: &YapfastWindow, query: &str, columns: usize) {
    let mut adapter = adapter.borrow_mut();
    let (rows, sections) = {
        let custom = adapter.app.emoji_sets();
        // Closing the picker let go of the images made from the pictures still
        // kept, which won't arrive again.
        custom_emoji::add_images(
            custom
                .iter()
                .flat_map(|set| &set.emoji)
                .filter_map(|emoji| super::refresh::arrived(&adapter.app.state, emoji)),
        );
        // With no query, the Discord account's favourites, then the emoji it
        // uses most, or reacts with most for a reaction, as its other clients
        // keep them, and those this device reacts with.
        let (favorites, frequent) = if query.trim().trim_matches(':').is_empty() {
            let by_id: HashMap<&str, &yapfast_core::chat::CustomEmoji> = custom
                .iter()
                .flat_map(|set| &set.emoji)
                .map(|emoji| (emoji.id.as_str(), emoji))
                .collect();
            let lists = &adapter.app.state.discord_emojis;
            let item = window.get_react_item();
            let used = if item.is_empty() || item.starts_with("yapfast:") {
                &lists.frequent
            } else {
                &lists.reactions
            };
            let mut frequent = emoji::discord_keys(used, &by_id);
            for key in adapter.app.frequent_reactions(16) {
                if !frequent.iter().any(|(known, _)| *known == key) {
                    frequent.push((key, true));
                }
            }
            (emoji::discord_keys(&lists.favorites, &by_id), frequent)
        } else {
            Default::default()
        };
        // A search lists no Favorites, and keeps the stars it had.
        if query.trim().trim_matches(':').is_empty() {
            show_emoji_stars(window, &favorites);
        }
        emoji::rows(query, &favorites, &frequent, &custom, columns, |set| {
            let url = set.icon.clone()?;
            let icon = adapter.app.state.pictures.get(&url)?;
            Some((url, picture(icon)))
        })
    };
    // The rail lists the same sections the grid has, at the rows they start
    // and end at; matches have none, and it keeps those it jumps back to.
    if !sections.is_empty() {
        let rail: Vec<RailSection> = sections
            .iter()
            .map(|section| RailSection {
                name: section.icon.name.clone(),
                icon: section.icon.clone(),
                // The sticker picker's clock, for the one heading both share.
                glyph: emoji::section_glyph(section.icon.name.as_str()),
                top: section.top,
                end: section.end,
            })
            .collect();
        update_model(&adapter.models.emoji_rail, rail);
    }
    // Each server's icon heads its emoji in the rail, and need not be on
    // screen anywhere else, so the ones not in memory are asked for.
    let wanted: Vec<String> = sections
        .iter()
        .map(|section| section.icon_url.to_string())
        .filter(|url| !url.is_empty() && !adapter.app.state.pictures.contains_key(url))
        .collect();
    if !wanted.is_empty() {
        adapter.action(window, Action::WantedPictures(wanted));
    }
    let grid_height = rows.last().map_or(0.0, |row| row.top + row.height);
    update_model(&adapter.models.emoji_rows, rows);
    window.set_emoji_grid_height(grid_height);
    // The rows where the grid is scrolled to, its top for a grid built for a
    // search, are made ready with those around them, so the first scroll finds
    // them drawn.
    let (first, last) = adapter.emoji_rows_in_sight();
    adapter.emoji_rows_filled = ready_rows(first, last);
    // The grid shares the width it shows at among these, so its cells need the
    // count the rows were built with.
    window.set_emoji_columns(columns as i32);
    // Matches have no sections; the sidebar keeps those it jumps back to.
    if !sections.is_empty() {
        update_model(&adapter.models.emoji_sections, sections);
    }
    // A grid laid out again is made of new cells, and the custom emoji whose
    // pictures this device already holds are drawn at once rather than waiting
    // for one to arrive, which a drag of the picker's edge would not bring.
    // Only the rows near those in sight hold their custom emoji's pictures;
    // see `let_go_of_far_emoji`.
    // A grid built again sweeps every row once, for what it made from
    // pictures already kept.
    let rows = adapter.models.emoji_rows.row_count();
    adapter.emoji_grid.custom_held = (rows > 0).then(|| (0, rows - 1));
    emoji::fill_pictures_in(
        &adapter.models.emoji_rows,
        first.saturating_sub(FETCH_ROWS),
        last.saturating_add(FETCH_ROWS),
    );
    emoji::fill_section_pictures(&adapter.models.emoji_sections);
    // The rail shows every section's icon at once, so the first emoji of each
    // server without an icon of its own is asked for with the rows in sight.
    let icons: Vec<String> = adapter
        .models
        .emoji_sections
        .iter()
        .filter(|section| section.icon_url.is_empty() && section.icon.picture.size().width == 0)
        .filter_map(|section| Some(section.icon.key.rsplit_once(':')?.1.to_owned()))
        .collect();
    request_custom_pictures(&mut adapter, window, &icons);
    prepare_emoji_rows(&mut adapter, window, first, last);
    // The rest of the account's emoji go to the disk cache behind these, once
    // a session, so a scroll reads them from there rather than Discord.
    adapter.action(window, Action::CacheEmojiPictures);
}

/// Starts watching a remote participant's stream (or focuses it if already watched).
/// Shows the replacement dialog when four remote streams are already watched.
pub(super) fn add_stream(adapter: &mut Adapter, window: &YapfastWindow, id: &str) {
    let is_already_watching = adapter
        .app
        .state
        .voice
        .watching
        .iter()
        .any(|w| w.user == id);
    if is_already_watching {
        if window.get_dm_call_mode() {
            window.set_voice_grid_mode(false);
        }
        adapter.call_focus = Some(super::tiles::Focus::Stream(id.to_owned()));
        adapter.show_stage(window);
        return;
    }
    let Some(request) = voice::StreamRequest::new(
        &adapter.app.state.voice,
        adapter.app.discord_generation(),
        id.to_owned(),
    ) else {
        adapter.show_local_notice(
            window,
            super::i18n::tr(
                "This stream is no longer available.",
                "Этот стрим больше недоступен.",
            )
            .to_owned(),
            4,
        );
        return;
    };
    if !adapter.app.state.can_join_voice(&request.room) {
        adapter.show_local_notice(
            window,
            super::i18n::tr(
                "You do not have permission to watch this stream.",
                "Недостаточно прав для просмотра этого стрима.",
            )
            .to_owned(),
            4,
        );
        return;
    }
    if adapter.app.state.voice.watching.len() >= 4 {
        let target_name = adapter
            .app
            .state
            .voice
            .participants
            .iter()
            .find(|p| p.id == id)
            .map(|p| display_part(&p.user).to_owned())
            .unwrap_or_else(|| id.to_owned());
        let rows: Vec<StreamLimitRow> = adapter
            .app
            .state
            .voice
            .watching
            .iter()
            .map(|w| {
                let detail = adapter
                    .app
                    .state
                    .voice
                    .watch_stats
                    .get(&w.user)
                    .map(voice::WatchStats::format_label)
                    .unwrap_or_default();
                StreamLimitRow {
                    id: w.user.clone().into(),
                    name: w.name.clone().into(),
                    detail: detail.into(),
                }
            })
            .collect();
        adapter.pending_stream_limit_target = Some(request);
        window.set_stream_limit_target_name(target_name.into());
        window.set_stream_limit_rows(ModelRc::new(VecModel::from(rows)));
        window.set_stream_limit_open(true);
        return;
    }
    // Clear any stale frame for this participant before starting the watch.
    if let Some(pos) = adapter
        .app
        .state
        .voice
        .participants
        .iter()
        .position(|p| p.id == id)
    {
        if pos < adapter.models.stream_frames.row_count() {
            adapter
                .models
                .stream_frames
                .set_row_data(pos, slint::Image::default());
        }
        if let Some(mut row) = adapter.models.participants.row_data(pos)
            && row.stream_ready
        {
            row.stream_ready = false;
            adapter.models.participants.set_row_data(pos, row);
        }
    }
    // Ensure currently focused stream stays firmly focused so adding does not visually interrupt it
    if adapter.call_focus.is_none() && !(window.get_dm_call_mode() && window.get_voice_grid_mode())
    {
        let current_first = adapter
            .app
            .state
            .voice
            .watching
            .first()
            .map(|w| w.user.clone());
        if let Some(u) = current_first {
            adapter.call_focus = Some(super::tiles::Focus::Stream(u));
        }
    }
    adapter.action(window, Action::Voice(voice::Command::AddStream(request)));
}

pub(super) fn bind_callbacks(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    super::media_fx::bind(window, adapter);
    #[cfg(feature = "discord")]
    super::account_settings::bind(window, adapter);
    super::app_commands::bind(window, adapter);
    super::games::bind(window, adapter);
    super::keybinds::bind(window, adapter);
    super::gifs::bind(window, adapter);
    super::stickers::bind(window, adapter);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_open_sticker(move |item, index| {
            let Some(window) = weak.upgrade() else { return };
            let mut adapter = state.borrow_mut();
            let item = item.to_string();
            let index = index.max(0) as usize;
            adapter.sticker_card = Some((item.clone(), index));
            let card = messages::sticker_card(&adapter.app, &item, index);
            let server = card.server.to_string();
            window.set_sticker_card(card);
            window.set_sticker_card_open(true);
            if !server.is_empty() {
                adapter.action(&window, Action::PreviewServer(server));
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_emoji_favorite(move |key| {
            let Some(window) = weak.upgrade() else { return };
            // Discord's settings keep it by its id or its Discord name.
            let Some(name) = emoji::discord_name(&key) else {
                return;
            };
            state
                .borrow_mut()
                .action(&window, Action::FavoriteEmoji(name));
            // The grid again, so its Favorites section and the stars follow;
            // a search keeps its matches and shows the star alone.
            let query = window.get_emoji_query();
            if query.trim().trim_matches(':').is_empty() {
                let columns = window.get_emoji_columns().max(1) as usize;
                show_emoji(&state, &window, query.as_str(), columns);
            } else {
                let favorites = {
                    let adapter = state.borrow();
                    let custom = adapter.app.emoji_sets();
                    let by_id: HashMap<&str, &yapfast_core::chat::CustomEmoji> = custom
                        .iter()
                        .flat_map(|set| &set.emoji)
                        .map(|emoji| (emoji.id.as_str(), emoji))
                        .collect();
                    emoji::discord_keys(&adapter.app.state.discord_emojis.favorites, &by_id)
                };
                show_emoji_stars(&window, &favorites);
            }
        });
    }
    window
        .global::<EmojiFavorites>()
        .on_is_favorite(|key, _| EMOJI_FAVORITES.with_borrow(|set| set.contains(key.as_str())));
    super::polls::bind(window, adapter);
    super::call_link::bind(window, adapter);
    super::server_settings::bind(window, adapter);
    super::channel_settings::bind(window, adapter);
    super::title_bar::bind(window, adapter);
    // UI bindings can request images while refresh borrows the adapter.
    // Deliver their requests in one batch after the current UI work.
    let pending = Rc::new(RefCell::new(HashSet::new()));
    let timer = Rc::new(slint::Timer::default());
    let last = Rc::new(Cell::new(None));
    let state = Rc::downgrade(adapter);
    let weak = window.as_weak();
    window
        .global::<PictureStore>()
        .on_picture(|url, _revision| avatar_picture(url.as_str()));
    // An animated emoji's frame, by the name the picker knows it by; a still
    // one has none and keeps its picture.
    window
        .global::<EmojiAnimations>()
        .on_frame(|key, _revision| {
            i_slint_core::yapfast_emoji::frame_of_key(key.as_str()).unwrap_or_default()
        });
    let emoji_surfaces = Rc::new(slint::Timer::default());
    let emoji_state = state.clone();
    let emoji_window = weak.clone();
    window.on_emoji_surfaces_changed(move || {
        if !emoji_surfaces.running() {
            let (state, weak) = (emoji_state.clone(), emoji_window.clone());
            emoji_surfaces.start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
                if let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) {
                    adapter.borrow_mut().show_emoji_animations(&window);
                }
            });
        }
    });
    window
        .global::<PictureStore>()
        .on_animated(|url| animated_url(url.as_str()).into());
    window
        .global::<PictureStore>()
        .on_frames(|url, _revision| avatar_animation(url.as_str()).0);
    window
        .global::<PictureStore>()
        .on_delays(|url, _revision| avatar_animation(url.as_str()).1);
    window
        .global::<PictureStore>()
        .on_plays(|url, _revision| picture_plays(url.as_str()));
    window.global::<PictureStore>().on_request(move |url| {
        if url.is_empty() {
            return;
        }
        pending.borrow_mut().insert(url.to_string());
        if !timer.running() {
            let (pending, state, weak) = (pending.clone(), state.clone(), weak.clone());
            timer.start(
                slint::TimerMode::SingleShot,
                report_delay(&last),
                move || {
                    let urls = pending.borrow_mut().drain().collect();
                    if let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) {
                        adapter
                            .borrow_mut()
                            .action(&window, Action::LoadPictures(urls));
                    }
                },
            );
        }
    });
    let timer = Rc::new(slint::Timer::default());
    let last = Rc::new(Cell::new(None));
    let state = Rc::downgrade(adapter);
    let weak = window.as_weak();
    window.on_media_viewport(move || {
        if timer.running() {
            return;
        }
        let (state, weak) = (state.clone(), weak.clone());
        timer.start(
            slint::TimerMode::SingleShot,
            report_delay(&last),
            move || {
                let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) else {
                    return;
                };
                let mut adapter = adapter.borrow_mut();
                let messages = &adapter.app.state.messages;
                let Some(room) = adapter.app.state.selected.clone() else {
                    return;
                };
                if messages.is_empty() || window.get_top_index() < 0 {
                    return;
                }
                const MARGIN: usize = 6;
                let first = (window.get_top_index() as usize).min(messages.len() - 1);
                let last = (window.get_bottom_index().max(window.get_top_index()) as usize)
                    .min(messages.len() - 1);
                let items = messages[first.saturating_sub(MARGIN)
                    ..=last.saturating_add(MARGIN).min(messages.len() - 1)]
                    .iter()
                    .map(|message| message.item.clone())
                    .collect();
                let at_end = window.invoke_timeline_at_end();
                adapter.action(
                    &window,
                    Action::VisibleMessages {
                        room,
                        items,
                        at_end,
                    },
                );
                adapter.schedule_idle_trim(&window);
            },
        );
    });
    // The thread beside the open channel reports its rows in view the same
    // way, the latest of those a burst of scrolling reported.
    let timer = Rc::new(slint::Timer::default());
    let last = Rc::new(Cell::new(None));
    let range = Rc::new(Cell::new((-1, -1)));
    let state = Rc::downgrade(adapter);
    let weak = window.as_weak();
    window.on_aside_viewport(move |top, bottom| {
        range.set((top, bottom));
        if timer.running() {
            return;
        }
        let (state, weak, range) = (state.clone(), weak.clone(), range.clone());
        timer.start(
            slint::TimerMode::SingleShot,
            report_delay(&last),
            move || {
                let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) else {
                    return;
                };
                let mut adapter = adapter.borrow_mut();
                let Some(aside) = &adapter.app.state.aside else {
                    return;
                };
                let (top, bottom) = range.get();
                let messages = &aside.messages;
                if messages.is_empty() || top < 0 {
                    return;
                }
                const MARGIN: usize = 6;
                let first = (top as usize).min(messages.len() - 1);
                let last = (bottom.max(top) as usize).min(messages.len() - 1);
                let items = messages[first.saturating_sub(MARGIN)
                    ..=last.saturating_add(MARGIN).min(messages.len() - 1)]
                    .iter()
                    .map(|message| message.item.clone())
                    .collect();
                let room = aside.room.clone();
                adapter.action(
                    &window,
                    Action::VisibleMessages {
                        room,
                        items,
                        at_end: false,
                    },
                );
                adapter.schedule_idle_trim(&window);
            },
        );
    });
    macro_rules! bind {
        ($callback:ident, $action:expr) => {{
            let adapter = adapter.clone();
            let weak = window.as_weak();
            window.$callback(move || {
                if let Some(window) = weak.upgrade() {
                    adapter.borrow_mut().action(&window, $action);
                }
            });
        }};
    }
    bind!(on_explore_preview, Action::Preview);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_use_button(move |item, custom_id| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::UseButton {
                        item: item.to_string(),
                        custom_id: custom_id.to_string(),
                    },
                );
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_open_select(move |item, custom_id| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::OpenSelect {
                        item: item.to_string(),
                        custom_id: custom_id.to_string(),
                    },
                );
            }
        });
    }
    bind!(on_bot_select_close, Action::CloseSelect);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_bot_select_search(move |query| {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::SearchSelect(query.to_string()));
            }
        });
    }
    bind!(on_bot_modal_submit, Action::SubmitModal);
    // A form's file upload takes files from the same dialog as the
    // composer's.
    {
        let state = adapter.clone();
        window.on_bot_modal_choose_files(move |index| {
            let index = index.max(0) as usize;
            let weak = Rc::downgrade(&state);
            state.borrow_mut().dialog(async move {
                let files = rfd::AsyncFileDialog::new()
                    .set_title(super::i18n::tr("Choose files", "Выберите файлы"))
                    .pick_files()
                    .await;
                if let (Some(files), Some(adapter)) = (files, weak.upgrade()) {
                    let window = adapter.borrow().window.upgrade();
                    if let Some(window) = window {
                        let files = files.iter().map(|file| file.path().to_owned()).collect();
                        adapter
                            .borrow_mut()
                            .action(&window, Action::AddModalFiles { index, files });
                    }
                }
            });
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_bot_modal_remove_file(move |index, file| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::RemoveModalFile {
                        index: index.max(0) as usize,
                        file: file.max(0) as usize,
                    },
                );
            }
        });
    }
    bind!(on_bot_modal_close, Action::CloseModal);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_bot_modal_open_select(move |index| {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::OpenModalSelect(index as usize));
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_bot_select_toggle(move |index| {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::ToggleSelect(index as usize));
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_bot_modal_field_edited(move |index, value| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::SetModalField {
                        index: index as usize,
                        value: value.to_string(),
                    },
                );
            }
        });
    }
    bind!(on_restore, Action::Restore);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_logout(move || {
            #[cfg(feature = "discord")]
            yapfast_core::yapfast_discord::net::reset_connectivity_session();
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(&window, Action::Logout);
            }
        });
    }
    bind!(on_refresh_trust, Action::RefreshTrust);
    bind!(on_retry_sync, Action::RetrySync);
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_navigate_dms(move || {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .navigate_transition(&window, Navigation::DirectMessages);
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_read_all_notifications(move || {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::ReadAllNotifications);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_send(move || {
            let Some(window) = weak.upgrade() else { return };
            // Sending goes to the newest message, as Discord does, so the sent one shows.
            // From a window of older messages, that's once the newest replace it:
            // following its end before then would load earlier pages as they go in.
            if window.get_can_send() {
                if window.get_detached() {
                    adapter.borrow_mut().latest_due = true;
                } else {
                    window.invoke_scroll_to_latest();
                }
            }
            adapter.borrow_mut().action(&window, Action::Send);
        });
    }
    bind!(on_earlier, Action::Earlier);
    bind!(on_later, Action::Later);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_jump_to_present(move || {
            let Some(window) = weak.upgrade() else { return };
            // The newest messages show at the end once they replace the window.
            adapter.borrow_mut().latest_due = true;
            adapter.borrow_mut().action(&window, Action::JumpToPresent);
        });
    }
    bind!(on_jump_to_unread, Action::JumpToUnread);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_reading_changed(move |reading| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::Reading(reading));
            }
        });
    }
    bind!(on_accept_request, Action::AnswerRequest(true));
    bind!(on_enlarge_profile, Action::EnlargeProfile);
    bind!(on_close_profile, Action::CloseProfile);
    bind!(on_ignore_request, Action::AnswerRequest(false));
    bind!(on_leave_voice, Action::Voice(voice::Command::Leave));
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_message_from_profile(move |user, text| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(
                &window,
                Action::MessageFromProfile {
                    user: user.into(),
                    text: text.into(),
                },
            );
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_message_person(move |user| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::MessagePerson(user.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_befriend(move |user| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::Befriend(user.to_string()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_unblock(move |user| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(
                &window,
                Action::ChangeRelationship {
                    user: user.to_string(),
                    change: yapfast_core::chat::RelationshipChange::Unblock,
                },
            );
        }
    });
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_block_person(move |user| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::ChangeRelationship {
                        user: user.to_string(),
                        change: yapfast_core::chat::RelationshipChange::Block,
                    },
                );
            }
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_remove_friend_request(move |user| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::RemoveFriendRequest(user.to_string()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_start_call(move || {
        if let Some(window) = weak.upgrade() {
            let id = state.borrow().app.state.selected.clone();
            if let Some(id) = id {
                state
                    .borrow_mut()
                    .action(&window, Action::RequestJoinVoice(id));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_start_video_call(move || {
        if let Some(window) = weak.upgrade() {
            let id = state.borrow().app.state.selected.clone();
            if let Some(id) = id {
                state
                    .borrow_mut()
                    .action(&window, Action::StartVideoCall(id));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_answer_call(move |room, accept| {
        if let Some(window) = weak.upgrade() {
            let room = room.to_string();
            state.borrow_mut().action(
                &window,
                if accept {
                    Action::AcceptCall(room)
                } else {
                    Action::DeclineCall(room)
                },
            );
        }
    });
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_silence_call(move |room| {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::SilenceCall(room.into()));
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_join_with_camera(move |room| {
            if let Some(window) = weak.upgrade()
                && window.get_call_shown()
                && !window.get_voice_here()
                && window.get_call_room() == room
                && window.get_can_film()
                && window.get_can_join()
            {
                state
                    .borrow_mut()
                    .action(&window, Action::StartVideoCall(room.into()));
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_watch_call_stream(move |room, user| {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().action(
                    &window,
                    Action::WatchCallStream {
                        room: room.into(),
                        user: user.into(),
                    },
                );
            }
        });
    }
    bind!(on_confirm_switch, Action::ConfirmVoiceSwitch);
    bind!(on_cancel_switch, Action::CancelVoiceSwitch);
    bind!(on_dismiss_voice_error, Action::DismissVoiceError);
    bind!(on_refresh_devices, Action::Voice(voice::Command::Devices));
    bind!(on_confirm_delete_message, Action::ConfirmDelete);
    bind!(on_cancel_delete, Action::CancelDelete);
    bind!(on_cancel_compose, Action::CancelCompose);
    bind!(
        on_toggle_reply_ping,
        Action::ToggleReplyPing { aside: false }
    );
    bind!(
        on_aside_toggle_reply_ping,
        Action::ToggleReplyPing { aside: true }
    );
    bind!(on_aside_close, Action::CloseAside);
    bind!(on_aside_expand, Action::ExpandAside);
    bind!(on_aside_earlier, Action::AsideEarlier);
    bind!(on_aside_send, Action::SendAside);
    bind!(on_aside_cancel_compose, Action::CancelAsideCompose);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_aside_draft_edited(move |text| {
            let Some(window) = weak.upgrade() else { return };
            let mut adapter = adapter.borrow_mut();
            if adapter.app.state.aside_draft() != text.as_str() {
                adapter.action(&window, Action::SetAsideDraft(text.into()));
            }
        });
    }
    bind!(on_close_forward, Action::CloseForward);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_close_switcher(move || {
            if let Some(window) = weak.upgrade() {
                let mut ad = adapter.borrow_mut();
                ad.action(&window, Action::CloseSwitcher);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_dismiss_notice(move || {
            if let Some(window) = weak.upgrade() {
                let errors = window.global::<AttachmentErrors>();
                if !errors.get_message().is_empty() {
                    errors.set_item(SharedString::default());
                    errors.set_index(-1);
                    errors.set_message(SharedString::default());
                }
                adapter.borrow_mut().clear_local_notice(&window);
                adapter.borrow_mut().action(&window, Action::DismissNotice);
            }
        });
    }
    {
        let adapter = adapter.clone();
        window.on_open_notice_action(move || {
            let path = {
                #[cfg(test)]
                {
                    let mut ad = adapter.borrow_mut();
                    let path = ad
                        .local_notice_action
                        .as_ref()
                        .map(|(_, path)| path.clone());
                    if let Some(p) = &path {
                        ad.revealed_clip_paths.push(p.clone());
                    }
                    path
                }
                #[cfg(not(test))]
                {
                    adapter
                        .borrow()
                        .local_notice_action
                        .as_ref()
                        .map(|(_, path)| path.clone())
                }
            };
            if let Some(path) = path {
                #[cfg(not(test))]
                browser::reveal_in_file_manager(&path);
                #[cfg(test)]
                let _ = path;
            }
        });
    }
    bind!(
        on_dismiss_account_restriction,
        Action::DismissAccountRestriction
    );
    bind!(on_dismiss_composer_error, Action::DismissComposerError);
    bind!(on_close_image, Action::CloseImage);
    bind!(on_view_profile_avatar, Action::ViewProfileAvatar);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_view_image(move |item, index| {
            if let Some(window) = weak.upgrade() {
                let action = Action::ViewImage {
                    item: item.into(),
                    index: usize::try_from(index).unwrap_or_default(),
                };
                adapter.borrow_mut().action(&window, action);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_view_image_in_room(move |room, item, index| {
            if let Some(window) = weak.upgrade() {
                let action = Action::ViewImageInRoom {
                    room: room.into(),
                    item: item.into(),
                    index: usize::try_from(index).unwrap_or_default(),
                };
                adapter.borrow_mut().action(&window, action);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_step_image(move |step| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::StepImage(step as isize));
            }
        });
    }
    macro_rules! bind_item {
        ($callback:ident, $action:expr) => {{
            let adapter = adapter.clone();
            let weak = window.as_weak();
            window.$callback(move |item| {
                if let Some(window) = weak.upgrade() {
                    adapter.borrow_mut().action(&window, $action(item.into()));
                }
            });
        }};
    }
    bind_item!(on_reply, Action::Reply);
    bind_item!(on_jump_to, Action::Jump);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_jump_in_room(move |room, item| {
            if let Some(window) = weak.upgrade() {
                let (room, item) = (room.into(), item.into());
                adapter
                    .borrow_mut()
                    .action(&window, Action::JumpInRoom { room, item });
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_prepare_menu(move |id, person| {
            if let Some(window) = weak.upgrade() {
                let menu = menus::menu(&adapter.borrow(), &id, person);
                menus::show(&window, menu);
            }
        });
    }
    {
        let adapter = adapter.clone();
        window.on_may_create_channel(move |category| {
            adapter.borrow().app.may_create_channel(&category)
        });
    }
    {
        let adapter = adapter.clone();
        // An empty category's heading names the category itself.
        window.on_category_of(move |room| {
            let app = &adapter.borrow().app;
            app.category_of(&room)
                .or_else(|| app.state.is_category(&room).then(|| room.to_string()))
                .unwrap_or_default()
                .into()
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_choose_menu(move |target, person, id| {
            if let Some(window) = weak.upgrade() {
                menus::choose(
                    &mut adapter.borrow_mut(),
                    &window,
                    target.into(),
                    person,
                    &id,
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_show_friend_profile(move |user, large| {
            if let Some(window) = weak.upgrade() {
                let user = user.into();
                adapter
                    .borrow_mut()
                    .action(&window, Action::ShowFriendProfile { user, large });
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_enlarge_panel_profile(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut adapter = adapter.borrow_mut();
            if let Some(room) = adapter.app.state.selected.clone() {
                adapter.action(&window, Action::ShowDmProfile(room));
            }
        });
    }
    bind_item!(
        on_show_profile,
        (|user| Action::ShowProfile { user, large: false })
    );
    bind_item!(on_edit, Action::Edit);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_edit_last(move || {
            let Some(window) = weak.upgrade() else { return };
            adapter.borrow_mut().action(&window, Action::EditLast);
            // The message's text, with the cursor after it.
            let end = window.get_draft().len();
            window.invoke_place_composer_caret(i32::try_from(end).unwrap_or(i32::MAX));
        });
    }
    bind_item!(on_request_delete, Action::RequestDelete);
    bind_item!(on_delete_now, Action::DeleteNow);
    bind_item!(on_pin_message, Action::PinMessage);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_mark_unread(move |item| {
            let Some(window) = weak.upgrade() else { return };
            let target = {
                let ad = adapter.borrow();
                let room = ad.app.state.selected.clone();
                let msg_id = ad
                    .app
                    .state
                    .message(item.as_str())
                    .map(|m| m.id.clone())
                    .unwrap_or_else(|| item.to_string());
                room.map(|room| (room, msg_id))
            };
            if let Some((room, message)) = target {
                adapter
                    .borrow_mut()
                    .action(&window, Action::MarkUnread { room, message });
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_toggle_bookmark(move |item| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let item = item.to_string();
            ad.sync_account_bookmarks();
            let Some(room) = ad.app.state.room_of(&item).cloned() else {
                return;
            };
            let mut items = ad.active_bookmarks().to_vec();
            if let Some(pos) = items.iter().position(|b| b.id == item && b.room == room) {
                items.remove(pos);
            } else if let Some(msg) = ad.app.state.message(&item) {
                let author = msg.author.clone();
                let body = msg.body.chars().take(180).collect::<String>();
                let time = yapfast_core::clock::time_on(msg.timestamp, ad.layout.twelve_hour_clock);
                if items.len() >= 200 {
                    ad.show_local_notice(
                        &window,
                        super::i18n::tr(
                            "200 bookmarks saved. Remove one before adding another.",
                            "Сохранено 200 закладок. Перед добавлением удалите одну.",
                        )
                        .into(),
                        5,
                    );
                    return;
                }
                let room_name = ad
                    .app
                    .state
                    .rooms
                    .iter()
                    .find(|r| r.id == room)
                    .map(|r| r.name.clone())
                    .unwrap_or_default();
                items.insert(
                    0,
                    SavedBookmark {
                        id: item,
                        room,
                        room_name,
                        author,
                        body,
                        time,
                    },
                );
            }
            ad.commit_bookmarks(&window, items);
            ad.restyle = true;
            ad.refresh(&window);
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_jump_bookmark(move |room, item| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let room_str = room.to_string();
            let item_str = item.to_string();
            // Provide clear localized feedback when a bookmarked channel/message cannot be opened,
            // never silently deleting the bookmark.
            let target_room = ad.app.state.rooms.iter().find(|r| r.id == room_str);
            let is_discord =
                yapfast_core::network::Network::of(&room_str) == yapfast_core::network::Network::Discord;
            if !ad.active_bookmarks().iter().any(|b|b.room==room_str && b.id==item_str) {
                ad.show_local_notice(&window,super::i18n::tr("Bookmark unavailable for this account.","Закладка недоступна этому аккаунту.").into(),5);
                return;
            }
            if is_discord && ad.app.state.discord_user.is_none() {
                ad.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Cannot open bookmark: Discord account is not signed in.",
                        "Не удалось открыть закладку: аккаунт Discord не подключён.",
                    )
                    .to_owned(),
                    5,
                );
                return;
            }
            if is_discord && !ad.app.state.discord_online && target_room.is_none() {
                ad.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Cannot open bookmark while offline. Try again once reconnected.",
                        "Не удалось открыть закладку без сети. Повторите после переподключения.",
                    )
                    .to_owned(),
                    5,
                );
                return;
            }
            match target_room {
                None => {
                    ad.show_local_notice(
                        &window,
                        super::i18n::tr(
                            "Cannot open bookmark: channel was removed or is unavailable for this account.",
                            "Не удалось открыть закладку: канал удалён или недоступен для этого аккаунта.",
                        )
                        .to_owned(),
                        5,
                    );
                    return;
                }
                Some(r) if r.locked => {
                    ad.show_local_notice(
                        &window,
                        super::i18n::tr(
                            "Cannot open bookmark: missing permission to view this channel.",
                            "Не удалось открыть закладку: нет прав на просмотр этого канала.",
                        )
                        .to_owned(),
                        5,
                    );
                    return;
                }
                Some(_) => {}
            }
            ad.action(
                &window,
                Action::JumpInRoom {
                    room: room_str,
                    item: item_str,
                },
            );
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_remove_bookmark(move |id| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.sync_account_bookmarks();
            let id = id.as_str();
            let mut items = ad.active_bookmarks().to_vec();
            if let Some(index) = items.iter().position(|b| b.id == id) {
                items.remove(index);
            } else {
                return;
            }
            ad.commit_bookmarks(&window, items);
            ad.restyle = true;
            ad.refresh(&window);
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.global::<InviteCards>().on_join(move |code| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::JoinInviteCard(code.into()));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_voice_channel_status(move |status| {
            let Some(window) = weak.upgrade() else { return };
            let room = adapter.borrow().app.state.selected.clone();
            if let Some(room) = room {
                adapter.borrow_mut().action(
                    &window,
                    Action::SetVoiceChannelStatus {
                        room,
                        status: {
                            let s = status.trim().to_owned();
                            (!s.is_empty()).then_some(s)
                        },
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_toggle_forum_tag(move |tag| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ToggleForumTag(tag.into()));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_forum_sort(move |by_creation| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SetForumSort(by_creation));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_forum_gallery(move |gallery| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SetForumGallery(gallery));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_popout_stream(move |target| {
            let Some(window) = weak.upgrade() else { return };
            let target = target.to_string();
            let streamer_name = {
                let ad = adapter.borrow();
                if !valid_stream_target(&ad.app.state.voice, &target) {
                    return;
                }
                if target == "__local__" {
                    super::i18n::tr("Your screen", "Ваш экран").to_owned()
                } else {
                    ad.app
                        .state
                        .voice
                        .participants
                        .iter()
                        .find(|p| p.id == target)
                        .map(|p| p.user.clone())
                        .unwrap_or_else(|| target.clone())
                }
            };
            let adapter_rc = adapter.clone();
            adapter
                .borrow_mut()
                .popout
                .open(&window, adapter_rc, target, streamer_name);
            {
                let mut ad = adapter.borrow_mut();
                let ad = &mut *ad;
                ad.popout.sync_call(&window, &ad.app.state.voice);
                ad.stream_refresh_needed.set(true);
            }
            window.invoke_stream_tick();
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_toggle_stream_popout(move || {
            let Some(window) = weak.upgrade() else { return };
            let target = {
                let mut ad = adapter.borrow_mut();
                if ad.popout.active_target().is_some() {
                    ad.popout.close(&window);
                    ad.stream_refresh_needed.set(true);
                    if let Some(wake) = &ad.stream_wake {
                        wake();
                    }
                    return;
                }
                let voice = &ad.app.state.voice;
                let focused = window.get_watch_user();
                if matches!(ad.call_focus, Some(super::tiles::Focus::OwnScreen))
                    && voice.sharing.is_some()
                {
                    Some("__local__".to_owned())
                } else if !focused.is_empty()
                    && voice.watching.iter().any(|w| w.user == focused.as_str())
                {
                    Some(focused.to_string())
                } else if let Some(first) = voice.watching.first() {
                    Some(first.user.clone())
                } else if voice.sharing.is_some() {
                    Some("__local__".to_owned())
                } else {
                    None
                }
            };
            if let Some(target) = target {
                window.invoke_popout_stream(target.into());
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_save_stream_clip(move |user| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            if !ad.layout.instant_replay_plugin {
                ad.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Enable Stream Clips in Settings → Plugins first.",
                        "Сначала включите плагин Stream Clips в Настройки → Плагины.",
                    )
                    .to_owned(),
                    5,
                );
                return;
            }
            let target = if !user.is_empty() {
                user.to_string()
            } else {
                let voice = &ad.app.state.voice;
                match &ad.call_focus {
                    Some(super::tiles::Focus::OwnScreen) if voice.sharing.is_some() => {
                        "__local__".to_owned()
                    }
                    Some(super::tiles::Focus::Stream(focused))
                        if voice.watching.iter().any(|w| w.user == *focused) =>
                    {
                        focused.clone()
                    }
                    Some(super::tiles::Focus::Person(_)) => String::new(),
                    _ => {
                        let stream_count =
                            voice.watching.len() + usize::from(voice.sharing.is_some());
                        if stream_count == 1 {
                            if let Some(only) = voice.watching.first() {
                                only.user.clone()
                            } else {
                                "__local__".to_owned()
                            }
                        } else {
                            String::new()
                        }
                    }
                }
            };
            if target.is_empty() {
                ad.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Select a stream before saving a clip.",
                        "Выберите стрим перед сохранением клипа.",
                    )
                    .to_owned(),
                    4,
                );
                return;
            }
            if !valid_stream_target(&ad.app.state.voice, &target) {
                ad.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Stream is no longer active.",
                        "Стрим уже завершён или недоступен.",
                    )
                    .to_owned(),
                    4,
                );
                return;
            }
            let path = {
                #[cfg(test)]
                {
                    ad.clip_dir_override
                        .clone()
                        .map(|dir| {
                            dir.join(
                                chrono::Local::now()
                                    .format("clip-%Y%m%d-%H%M%S")
                                    .to_string(),
                            )
                        })
                        .unwrap_or_else(|| default_clip_base_path(&ad.root))
                }
                #[cfg(not(test))]
                {
                    default_clip_base_path(&ad.root)
                }
            };
            let session = ad.app.state.voice.media.session;
            let revision = ad.app.state.voice.stream_revision;
            ad.action(
                &window,
                Action::Voice(yapfast_core::voice::Command::SaveClip {
                    user: target,
                    path,
                    session,
                    revision,
                    at: std::time::Instant::now(),
                }),
            );
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_toggle_voice_overlay_positioning(move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let effective = on && ad.layout.voice_overlay_enabled;
            ad.overlay_positioning = effective;
            window.set_voice_overlay_positioning(effective);
            ad.sync_overlay(&window);
        });
    }
    {
        // Stage 5.1: live preview updates ONLY overlay properties without disk writes or restyle.
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_voice_overlay_preview_changed(move |opacity, scale| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let opacity = opacity.clamp(
                i32::from(overlay::MIN_OVERLAY_OPACITY),
                i32::from(overlay::MAX_OVERLAY_OPACITY),
            ) as u8;
            let scale = scale.clamp(
                i32::from(overlay::MIN_OVERLAY_SCALE),
                i32::from(overlay::MAX_OVERLAY_SCALE),
            ) as u16;
            ad.layout.voice_overlay_opacity = Some(opacity);
            ad.layout.voice_overlay_scale = Some(scale);
            ad.sync_overlay(&window);
        });
    }
    {
        // Stage 5.1: persist overlay slider values once on commit via coalesced atomic writer.
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_voice_overlay_committed(move |opacity, scale| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let opacity = opacity.clamp(
                i32::from(overlay::MIN_OVERLAY_OPACITY),
                i32::from(overlay::MAX_OVERLAY_OPACITY),
            ) as u8;
            let scale = scale.clamp(
                i32::from(overlay::MIN_OVERLAY_SCALE),
                i32::from(overlay::MAX_OVERLAY_SCALE),
            ) as u16;
            ad.layout.voice_overlay_opacity = Some(opacity);
            ad.layout.voice_overlay_scale = Some(scale);
            ad.sync_overlay(&window);
            ad.write_layout_soon();
        });
    }
    {
        // Stage 5.7: 5 independent animation category toggles with real decode/schedule gates.
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_animation_categories_changed(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            let anim = window.global::<AnimConfig>();
            let ui_menus = anim.get_anim_ui_menus();
            let avatars = window.get_anim_avatars();
            let gifs = window.get_anim_gifs();
            let emoji = window.get_anim_emoji();
            let profile_effects = window.get_anim_profile_effects();
            if !REDUCED_MOTION.get() {
                ad.layout.anim_ui_menus = Some(ui_menus);
            }
            ad.layout.anim_avatars = Some(avatars);
            ad.layout.anim_gifs = Some(gifs);
            ad.layout.anim_emoji = Some(emoji);
            ad.layout.anim_profile_effects = Some(profile_effects);
            ad.layout.show_cosmetics(&window);
            ad.show_emoji_animations(&window);
            ad.write_layout_soon();
        });
    }
    {
        // Stage 5.8: explicit one-time external Google Translate auto-translate consent.
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_confirm_translator_consent(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.sync_privacy_session(&window);
            window.set_translate_consent_open(false);
            let Some(room) = ad.pending_auto_translate_room.take() else {
                return;
            };
            if ad.translation_session.is_none()
                || !ad.app.state.translator_plugin
                || !ad.app.state.rooms.iter().any(|r| r.id == room && !r.locked)
            {
                return;
            }
            ad.layout.translator_external_consent = true;
            window.set_translator_consented(true);
            ad.app.dispatch(Action::SetAutoTranslationConsent(true));
            if !ad.app.state.auto_translate_rooms.contains(&room) {
                ad.action(&window, Action::ToggleAutoTranslateRoom(room));
            }
            ad.persist_translation_rooms();
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_cancel_translator_consent(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.pending_auto_translate_room = None;
            window.set_translate_consent_open(false);
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_reset_translator_consent(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.sync_privacy_session(&window);
            ad.pending_auto_translate_room = None;
            window.set_translate_consent_open(false);
            ad.layout.translator_external_consent = false;
            window.set_translator_consented(false);
            ad.action(&window, Action::SetAutoTranslationConsent(false));
            ad.persist_translation_rooms();
        });
    }
    {
        // Stage 5.9: default-OFF opt-in for including Message Logger deleted/edit history in Chat Export.
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_export_include_logger_toggled(move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.layout.export_include_logger = on;
            window.set_export_include_logger(on);
            ad.layout.write(&ad.root);
            ad.action(&window, Action::SetExportIncludeLogger(on));
        });
    }
    {
        let weak = window.as_weak();
        let state = Rc::downgrade(adapter);
        window.on_resource_monitor_toggled(move |on| {
            if let (Some(window), Some(state)) = (weak.upgrade(), state.upgrade())
                && let Ok(mut ad) = state.try_borrow_mut()
            {
                if on {
                    ad.sync_monitor(&window, false);
                } else {
                    ad.stop_resource_monitor(Some(&window));
                }
            }
        });
        let weak = window.as_weak();
        let state = Rc::downgrade(adapter);
        window.on_resource_monitor_ready(move || {
            if let (Some(window), Some(state)) = (weak.upgrade(), state.upgrade())
                && let Ok(mut ad) = state.try_borrow_mut()
            {
                ad.monitor_ready(&window);
            }
        });
    }
    #[cfg(feature = "discord")]
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_start_voice_record(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            if ad.voice_recorder.is_some() {
                return;
            }
            let Some(room) = ad.app.state.selected.clone() else {
                return;
            };
            if yapfast_core::network::Network::of(&room) != yapfast_core::network::Network::Discord
                || !ad.app.state.discord_linked
                || !ad.app.state.can_write()
            {
                return;
            }
            let account = ad.app.state.discord_user.clone();
            let discord_generation = ad.app.discord_generation();
            let mic = ad.app.state.voice.microphone.clone();
            match yapfast_core::voice_recorder::VoiceRecorder::start(mic) {
                Ok(recorder) => {
                    ad.voice_recording_seq = ad.voice_recording_seq.wrapping_add(1).max(1);
                    let session_id = ad.voice_recording_seq;
                    ad.voice_recorder = Some(super::ActiveVoiceRecording {
                        recorder,
                        room,
                        account,
                        discord_generation,
                        session_id,
                    });
                    window.set_voice_recording(true);
                    window.set_voice_record_time("0:00".into());
                    ad.models.voice_record_bars.set_vec(vec![0.1; 24]);
                    let weak_ad = Rc::downgrade(&adapter);
                    let weak_win = window.as_weak();
                    ad.voice_record_timer.start(
                        slint::TimerMode::Repeated,
                        Duration::from_millis(80),
                        move || {
                            let (Some(adapter), Some(win)) =
                                (weak_ad.upgrade(), weak_win.upgrade())
                            else {
                                return;
                            };
                            let Ok(mut ad) = adapter.try_borrow_mut() else {
                                return;
                            };
                            let (stale, mic_err, snapshot, max_hit) =
                                match ad.voice_recorder.as_ref() {
                                    Some(active) if active.session_id == session_id => (
                                        false,
                                        active.recorder.terminal_error(),
                                        active.recorder.live_snapshot(),
                                        active.recorder.max_duration_reached(),
                                    ),
                                    _ => (true, None, (0, Vec::new()), false),
                                };
                            if stale {
                                ad.voice_record_timer.stop();
                                return;
                            }
                            if let Some(err) = mic_err {
                                ad.cancel_voice_recording(Some(&win));
                                win.set_notice(
                                    format!(
                                        "{}: {err}",
                                        super::i18n::tr(
                                            "Voice recording stopped",
                                            "Запись голосового сообщения остановлена",
                                        )
                                    )
                                    .into(),
                                );
                                return;
                            }
                            let (elapsed_ms, bars) = snapshot;
                            let secs = elapsed_ms / 1000;
                            win.set_voice_record_time(
                                format!("{}:{:02}", secs / 60, secs % 60).into(),
                            );
                            ad.models.voice_record_bars.set_vec(bars);
                            if max_hit {
                                ad.voice_record_timer.stop();
                            }
                        },
                    );
                }
                Err(err) => {
                    tracing::warn!(%err, "could not start voice message recording");
                    window.set_notice(err.to_string().into());
                }
            }
        });
    }
    #[cfg(feature = "discord")]
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_cancel_voice_record(move || {
            let Some(window) = weak.upgrade() else { return };
            adapter.borrow_mut().cancel_voice_recording(Some(&window));
        });
    }
    #[cfg(feature = "discord")]
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_send_voice_record(move || {
            let Some(window) = weak.upgrade() else { return };
            let (active, runtime, seq) = {
                let mut ad = adapter.borrow_mut();
                ad.voice_record_timer.stop();
                ad.voice_recording_seq = ad.voice_recording_seq.wrapping_add(1);
                window.set_voice_recording(false);
                window.set_voice_record_time("0:00".into());
                ad.models.voice_record_bars.set_vec(Vec::new());
                let active = ad.voice_recorder.take();
                if let Some(ref rec) = active {
                    let origin_matches = ad.app.state.selected.as_deref()
                        == Some(rec.room.as_str())
                        && ad.app.state.discord_user == rec.account
                        && ad.app.discord_generation() == rec.discord_generation
                        && ad.app.state.discord_linked;
                    if !origin_matches {
                        drop(ad);
                        if let Some(stale) = active {
                            stale.recorder.request_stop();
                            adapter
                                .borrow()
                                .runtime
                                .handle()
                                .spawn_blocking(move || stale.recorder.cancel());
                        }
                        return;
                    }
                }
                if let Some(rec) = &active {
                    rec.recorder.request_stop();
                }
                (active, ad.runtime.clone(), ad.voice_recording_seq)
            };
            let Some(active) = active else {
                return;
            };
            let super::ActiveVoiceRecording {
                recorder,
                room,
                account,
                discord_generation,
                ..
            } = active;
            let adapter_weak = Rc::downgrade(&adapter);
            let win_weak = window.as_weak();
            let handle = runtime.handle();
            let _ = slint::spawn_local(async move {
                let encoded = match handle.spawn_blocking(move || recorder.finish()).await {
                    Ok(res) => res,
                    Err(err) => Err(anyhow::anyhow!("voice encode task failed: {err}")),
                };
                let (Some(ad), Some(win)) = (adapter_weak.upgrade(), win_weak.upgrade()) else {
                    return;
                };
                {
                    let borrowed = ad.borrow();
                    if borrowed.voice_recording_seq != seq
                        || borrowed.app.discord_generation() != discord_generation
                        || borrowed.app.state.discord_user != account
                        || !borrowed.app.state.discord_linked
                    {
                        return;
                    }
                }
                match encoded {
                    Ok(msg) => {
                        ad.borrow_mut().action(
                            &win,
                            Action::SendVoiceMessage {
                                room,
                                expected_account: account,
                                expected_generation: Some(discord_generation),
                                ogg: msg.ogg,
                                duration_secs: msg.duration_secs,
                                waveform: msg.waveform_base64,
                            },
                        );
                    }
                    Err(err) => {
                        tracing::warn!(%err, "failed to encode voice message");
                        win.set_notice(err.to_string().into());
                    }
                }
            });
        });
    }
    bind_item!(on_retry, Action::Retry);
    bind_item!(on_cancel_send, Action::CancelSend);
    bind_item!(on_start_forward, Action::StartForward);
    bind_item!(on_forward_choose, Action::ChooseForward);
    bind_item!(on_forward_send, Action::Forward);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_report_message(move |item, aside| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::OpenReportMessage {
                        item: item.into(),
                        aside,
                    },
                );
            }
        });
    }
    bind!(on_report_back, Action::ReportBack);
    bind!(on_report_retry_menu, Action::ReportRetryMenu);
    bind!(on_submit_report, Action::SubmitReport);
    bind!(on_close_report, Action::CloseReport);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_report_choose(move |target| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ReportChooseChild(i64::from(target)));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_report_toggle_option(move |element, value| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::ReportToggleOption {
                        element: element.into(),
                        value: value.into(),
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_open_switcher(move || {
            if let Some(window) = weak.upgrade()
                && !window.get_switcher_open()
            {
                adapter.borrow_mut().action(&window, Action::ToggleSwitcher);
            }
        });
    }
    bind_item!(on_switcher_search, Action::SearchSwitcher);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_switch_to(move |id| {
            let Some(window) = weak.upgrade() else { return };
            let mut ad = adapter.borrow_mut();
            ad.action(&window, Action::SwitchTo(id.into()));
        });
    }
    bind!(on_open_new_dm, Action::OpenNewDm);
    bind!(on_open_add_friend, Action::OpenAddFriend);
    bind!(on_open_requests, Action::OpenDmScreen(DmScreen::Requests));
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_inbox_opened(move || {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().refresh(&window);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_activity_clock(move || {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().refresh(&window);
            }
        });
    }
    bind!(on_go_back, Action::NavigateBack);
    bind!(on_go_forward, Action::NavigateForward);
    bind!(on_open_friends, Action::OpenDmScreen(DmScreen::Friends));
    bind!(on_open_browse, Action::BrowseChannels);
    bind_item!(on_message_friend, Action::MessagePerson);
    bind!(on_link_discord, Action::LinkDiscord);
    bind_item!(on_link_discord_token, Action::LinkDiscordToken);
    bind!(on_open_discord_captcha, Action::OpenDiscordCaptcha);
    bind!(on_cancel_discord_link, Action::CancelDiscordLink);
    bind!(on_unlink_discord, Action::UnlinkDiscord);
    bind!(on_close_add_friend, Action::CloseAddFriend);
    bind!(on_close_person, Action::ClosePersonDialog);
    bind!(on_close_invite, Action::CloseInvite);
    bind!(on_open_join_server, Action::OpenJoinServer);
    bind!(on_join_server, Action::JoinServer);
    bind!(on_authorize_oauth, Action::AuthorizeOAuth);
    bind!(on_close_oauth, Action::CloseOAuth);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_choose_oauth_guild(move |index| {
            let guild = {
                let adapter = adapter.borrow();
                adapter
                    .app
                    .state
                    .oauth
                    .as_ref()
                    .and_then(|dialog| dialog.preview.as_ref())
                    .and_then(|preview| {
                        preview
                            .guilds
                            .iter()
                            .filter(|guild| guild.can_add)
                            .nth(usize::try_from(index).unwrap_or_default())
                    })
                    .map(|guild| guild.id.clone())
            };
            if let (Some(window), Some(guild)) = (weak.upgrade(), guild) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ChooseOAuthGuild(guild));
            }
        });
    }
    bind!(on_redeem_gift, Action::RedeemGift);
    bind!(on_open_gift_in_browser, Action::OpenGiftInBrowser);
    bind!(on_close_gift, Action::CloseGift);
    bind!(on_open_join_captcha, Action::OpenJoinCaptcha);
    bind!(on_close_join, Action::CloseJoin);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_open_verification(move || {
            let server = {
                let adapter = adapter.borrow();
                let state = &adapter.app.state;
                state
                    .selected
                    .as_deref()
                    .and_then(|id| {
                        state
                            .servers
                            .iter()
                            .find(|s| s.channels.iter().any(|c| c == id))
                            .map(|s| s.id.clone())
                    })
                    .or_else(|| match &state.navigation {
                        Navigation::Server(id) => Some(id.clone()),
                        _ => None,
                    })
            };
            if let (Some(window), Some(server)) = (weak.upgrade(), server) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::OpenVerificationForm(server));
            }
        });
    }
    bind!(on_reload_verification, Action::ReloadVerificationForm);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_verification_terms(move |index, agreed| {
            if let (Some(window), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SetVerificationTerms { index, agreed });
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_verification_text(move |index, text| {
            if let (Some(window), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
                adapter.borrow_mut().action(
                    &window,
                    Action::SetVerificationText {
                        index,
                        text: text.into(),
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_set_verification_choice(move |index, choice| {
            if let (Some(window), Ok(index), Ok(choice)) = (
                weak.upgrade(),
                usize::try_from(index),
                usize::try_from(choice),
            ) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SetVerificationChoice { index, choice });
            }
        });
    }
    bind!(on_submit_verification, Action::SubmitVerificationForm);
    bind!(
        on_open_verification_in_browser,
        Action::OpenVerificationInBrowser
    );
    bind!(on_close_verification, Action::CloseVerificationForm);
    bind!(on_toggle_event_interest, Action::ToggleEventInterest);
    bind!(on_close_event, Action::CloseEvent);
    bind_item!(on_find_invite, Action::FindInvite);
    bind_item!(on_open_invite, Action::OpenInvite);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_make_invite(move |age, uses| {
            let pick = |list: &[u32], index: i32| {
                usize::try_from(index)
                    .ok()
                    .and_then(|index| list.get(index))
                    .copied()
            };
            if let (Some(window), Some(max_age), Some(max_uses)) = (
                weak.upgrade(),
                pick(&INVITE_AGES, age),
                pick(&INVITE_USES, uses),
            ) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::MakeInvite { max_age, max_uses });
            }
        });
    }
    bind!(on_close_channel, Action::CloseChannelDialog);
    bind!(on_edit_profile, Action::EditProfile);
    bind!(on_account_opened, Action::LoadOwnProfile);
    bind!(on_open_profile_wishlist, Action::OpenWishlist);
    {
        use yapfast_core::application::ProfileTab;
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_profile_tab_opened(move |page| {
            let tab = match page {
                0 => ProfileTab::Activity,
                3 => ProfileTab::Board,
                4 => ProfileTab::Wishlist,
                _ => return,
            };
            let weak = weak.clone();
            let adapter = adapter.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(window) = weak.upgrade() {
                    adapter
                        .borrow_mut()
                        .action(&window, Action::OpenProfileTab(tab));
                }
            });
        });
    }
    bind!(on_undo_profile, Action::UndoProfileEdits);
    bind!(on_save_profile, Action::SaveProfile);
    bind!(on_close_profile_editor, Action::CloseProfileEditor);
    bind!(on_unlock_nitro, Action::UnlockNitro);
    let profile_picture = |kind: i32| {
        if kind == 1 {
            ProfilePicture::Banner
        } else {
            ProfilePicture::Avatar
        }
    };
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_choose_server_tag({
            let (adapter, weak) = (adapter.clone(), weak.clone());
            move |server| {
                if let Some(window) = weak.upgrade() {
                    adapter
                        .borrow_mut()
                        .action(&window, Action::ChooseServerTag(server.to_string()));
                }
            }
        });
        window.on_edit_own_note({
            let (adapter, weak) = (adapter.clone(), weak.clone());
            move || {
                if let Some(window) = weak.upgrade() {
                    let user = adapter.borrow().app.state.discord_user.clone();
                    if let Some(user) = user {
                        adapter.borrow_mut().action(
                            &window,
                            Action::AskPerson {
                                user,
                                ask: yapfast_core::application::PersonAsk::Note,
                            },
                        );
                    }
                }
            }
        });
        window.on_choose_name_style({
            let (adapter, weak) = (adapter.clone(), weak.clone());
            move |font, effect, colours| {
                if let Some(window) = weak.upgrade() {
                    adapter.borrow_mut().action(
                        &window,
                        Action::ChooseNameStyle {
                            font: u8::try_from(font).unwrap_or(11),
                            effect: u8::try_from(effect.max(1)).unwrap_or(1),
                            colours: colours.to_string(),
                        },
                    );
                }
            }
        });
        // The name style window draws each candidate as names are drawn
        // everywhere else, from its font, effect and colours as hex.
        window
            .global::<NameStyles>()
            .on_row(|font, effect, key, text| {
                let colours = key_colours(&key);
                super::name_style::row(
                    Some(&yapfast_core::chat::NameStyle::new(
                        u8::try_from(font).unwrap_or(11),
                        u8::try_from(effect.max(1)).unwrap_or(1),
                        if colours.is_empty() {
                            &[0xf0_f0_f2]
                        } else {
                            &colours
                        },
                    )),
                    &text,
                )
            });
        window.global::<NameStyles>().on_stripe(|key, index| {
            let colours = key_colours(&key);
            colours
                .get(usize::try_from(index).unwrap_or(0) % colours.len().max(1))
                .map_or_else(slint::Color::default, |rgb| {
                    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, *rgb as u8)
                })
        });
        window.global::<NameStyles>().on_contains(|text, query| {
            text.to_lowercase()
                .contains(query.trim().to_lowercase().as_str())
        });
        window.on_key_part(|key, index| {
            key.split(',')
                .nth(index.max(0) as usize)
                .unwrap_or_default()
                .into()
        });
        // Spread evenly over five stops, however many colours it has.
        window.on_key_colour(|key, index| {
            let colours: Vec<[f32; 3]> = key_colours(&key)
                .into_iter()
                .map(|rgb| {
                    [
                        (rgb >> 16 & 255) as f32,
                        (rgb >> 8 & 255) as f32,
                        (rgb & 255) as f32,
                    ]
                })
                .collect();
            let (Some(first), Some(last)) = (colours.first(), colours.last()) else {
                return slint::Color::default();
            };
            let at = index.clamp(0, 4) as f32 / 4.0 * (colours.len() - 1) as f32;
            let low = at.floor() as usize;
            let (from, to) = (
                colours.get(low).unwrap_or(first),
                colours.get(low + 1).unwrap_or(last),
            );
            let part =
                |channel: usize| (from[channel] + (to[channel] - from[channel]) * at.fract()) as u8;
            slint::Color::from_rgb_u8(part(0), part(1), part(2))
        });
        window.on_format_hex(|colour| {
            format!(
                "{:02x}{:02x}{:02x}",
                colour.red(),
                colour.green(),
                colour.blue()
            )
            .into()
        });
        window.on_parse_hex(|text| {
            let hex = text.trim().trim_start_matches('#');
            let value = (hex.len() == 6)
                .then(|| u32::from_str_radix(hex, 16).ok())
                .flatten();
            value.map_or_else(slint::Color::default, |rgb| {
                slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
            })
        });
        window.on_write_profile(move |field, text| {
            let field = match field {
                0 => ProfileText::Name,
                1 => ProfileText::Pronouns,
                2 => ProfileText::Bio,
                4 => ProfileText::ThemeTop,
                5 => ProfileText::ThemeBottom,
                _ => ProfileText::Colour,
            };
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::WriteProfile {
                        field,
                        text: text.into(),
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_reset_profile_picture(move |kind| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ResetProfilePicture(profile_picture(kind)));
            }
        });
    }
    {
        let state = adapter.clone();
        window.on_pick_profile_picture(move |kind| {
            let kind = profile_picture(kind);
            let weak = Rc::downgrade(&state);
            state.borrow_mut().dialog(async move {
                let file = rfd::AsyncFileDialog::new()
                    .set_title(match kind {
                        ProfilePicture::Avatar => {
                            super::i18n::tr("Change Avatar", "Сменить аватар")
                        }
                        ProfilePicture::Banner => {
                            super::i18n::tr("Change Banner", "Сменить баннер")
                        }
                    })
                    .add_filter(
                        super::i18n::tr("Pictures", "Изображения"),
                        &["png", "jpg", "jpeg", "gif", "webp"],
                    )
                    .pick_file()
                    .await;
                if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                    let window = adapter.borrow().window.upgrade();
                    if let Some(window) = window {
                        let path = file.path().to_owned();
                        adapter
                            .borrow_mut()
                            .action(&window, Action::PickProfilePicture { kind, path });
                    }
                }
            });
        });
    }
    bind!(on_confirm_leave, Action::Leave);
    bind!(on_toggle_silent_leave, Action::ToggleSilentLeave);
    bind!(on_close_leave, Action::CloseLeave);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_save_channel(move || {
            let Some(window) = weak.upgrade() else { return };
            let kind = if window.get_channel_kind() == 1 {
                ChannelKind::Voice
            } else {
                ChannelKind::Text
            };
            let settings = ChannelSettings {
                name: window.get_channel_name().into(),
                ..Default::default()
            };
            adapter
                .borrow_mut()
                .action(&window, Action::SaveChannel { kind, settings });
        });
    }
    bind_item!(on_answer_person, Action::AnswerPerson);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_choose_person_option(move |index| {
            if let (Some(window), Ok(index)) = (weak.upgrade(), usize::try_from(index)) {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ChoosePersonOption(index));
            }
        });
    }
    bind_item!(on_add_friend, Action::AddFriend);
    bind!(on_open_status, Action::OpenStatusEditor);
    bind_item!(on_set_status, Action::SetStatus);
    bind!(on_close_status, Action::CloseStatusEditor);
    bind!(on_clear_status, Action::ClearCustomStatus);
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_save_status(move || {
        let Some(window) = weak.upgrade() else { return };
        let key = window.get_status_emoji().key.to_string();
        let action = Action::SetCustomStatus {
            emoji: (!key.is_empty()).then_some(key),
            text: window.get_status_text().to_string(),
            clear_after: match window.get_status_clear_after() {
                1 => ClearAfter::Minutes(30),
                2 => ClearAfter::Minutes(60),
                3 => ClearAfter::Minutes(240),
                4 => ClearAfter::Today,
                _ => ClearAfter::Never,
            },
        };
        state.borrow_mut().action(&window, action);
    });
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_middle_mark_read(move |id| {
            let Some(window) = weak.upgrade() else { return };
            adapter
                .borrow_mut()
                .action(&window, Action::MarkRead(id.into()));
            // Sidebar middle-click marks read without starting sidebar autoscroll,
            // while leaving timeline middle-click autoscroll untouched.
            let weak_cancel = weak.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(window) = weak_cancel.upgrade()
                    && window.global::<Autoscroll>().get_shown()
                {
                    window
                        .window()
                        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                            position: slint::LogicalPosition::new(0.0, 0.0),
                            delta_x: 0.0,
                            delta_y: 0.0,
                        });
                }
            });
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_peek_channel(move |id, x, y| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if !window.get_peek_channels() {
                return;
            }
            let mut ad = adapter.borrow_mut();
            let room_id = id.to_string();
            ad.peek_pending = Some((room_id, x, y));
            let state = Rc::downgrade(&adapter);
            let weak = weak.clone();
            ad.peek_due.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(220),
                move || {
                    let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) else {
                        return;
                    };
                    if !window.get_alt_held() || !window.get_peek_channels() {
                        return;
                    }
                    let pending = adapter.borrow_mut().peek_pending.take();
                    if let Some((room_id, px, py)) = pending {
                        window.set_peek_x(px);
                        window.set_peek_y(py);
                        adapter
                            .borrow_mut()
                            .action(&window, Action::PeekChannel(room_id));
                    }
                },
            );
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_peek_leave(move |id| {
            let mut ad = adapter.borrow_mut();
            if ad
                .peek_pending
                .as_ref()
                .is_some_and(|(pending_id, _, _)| pending_id == id.as_str())
            {
                ad.peek_due.stop();
                ad.peek_pending = None;
            }
            if ad
                .app
                .state
                .peek
                .as_ref()
                .is_some_and(|peek| peek.room == id.as_str())
                && let Some(window) = weak.upgrade()
            {
                ad.action(&window, Action::ClosePeek);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_stream_preview_hover(move |room, person, x, y, width, _height| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            if !person.live || person.elsewhere {
                return;
            }
            let target = super::StreamPreviewTarget {
                room: room.to_string(),
                user: person.id.to_string(),
                name: person.name.to_string(),
                initial: person.initial.to_string(),
                tint: person.tint,
                avatar: person.picture,
                local: person.local,
                x: x + width,
                y,
            };
            let mut ad = adapter.borrow_mut();
            ad.stream_preview_close_due.stop();
            ad.stream_preview_row_hovered = true;
            if ad
                .stream_preview_active
                .as_ref()
                .is_some_and(|active| active.room == target.room && active.user == target.user)
            {
                window.set_stream_preview_x(target.x);
                window.set_stream_preview_y(target.y);
                return;
            }
            // If another streamer's preview is already open, switch immediately
            // instead of flashing closed and waiting again.
            if ad.stream_preview_active.is_some() && window.get_stream_preview_open() {
                ad.open_stream_preview(&window, target);
                return;
            }
            ad.stream_preview_pending = Some(target);
            let state = Rc::downgrade(&adapter);
            let weak = weak.clone();
            ad.stream_preview_open_due.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(260),
                move || {
                    let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade()) else {
                        return;
                    };
                    let mut ad = adapter.borrow_mut();
                    if !ad.stream_preview_row_hovered {
                        ad.stream_preview_pending = None;
                        return;
                    }
                    if let Some(pending) = ad.stream_preview_pending.take() {
                        ad.open_stream_preview(&window, pending);
                    }
                },
            );
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_stream_preview_leave(move |room, user| {
            let mut ad = adapter.borrow_mut();
            if ad.stream_preview_pending.as_ref().is_some_and(|pending| {
                pending.room == room.as_str() && pending.user == user.as_str()
            }) {
                ad.stream_preview_open_due.stop();
                ad.stream_preview_pending = None;
            }
            let leaving_active = ad
                .stream_preview_active
                .as_ref()
                .is_some_and(|active| active.room == room.as_str() && active.user == user.as_str());
            if leaving_active || ad.stream_preview_active.is_none() {
                ad.stream_preview_row_hovered = false;
            }
            if leaving_active && !ad.stream_preview_card_hovered {
                let state = Rc::downgrade(&adapter);
                let weak = weak.clone();
                ad.stream_preview_close_due.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(260),
                    move || {
                        let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade())
                        else {
                            return;
                        };
                        let mut ad = adapter.borrow_mut();
                        if !ad.stream_preview_row_hovered && !ad.stream_preview_card_hovered {
                            ad.close_stream_preview(&window);
                        }
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_stream_preview_card_hover(move |hovered| {
            let mut ad = adapter.borrow_mut();
            ad.stream_preview_card_hovered = hovered;
            if hovered {
                ad.stream_preview_close_due.stop();
            } else if !ad.stream_preview_row_hovered && ad.stream_preview_active.is_some() {
                let state = Rc::downgrade(&adapter);
                let weak = weak.clone();
                ad.stream_preview_close_due.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(200),
                    move || {
                        let (Some(adapter), Some(window)) = (state.upgrade(), weak.upgrade())
                        else {
                            return;
                        };
                        let mut ad = adapter.borrow_mut();
                        if !ad.stream_preview_row_hovered && !ad.stream_preview_card_hovered {
                            ad.close_stream_preview(&window);
                        }
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_stream_preview_watch(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut ad = adapter.borrow_mut();
            let active = ad.stream_preview_active.clone();
            ad.close_stream_preview(&window);
            let Some(target) = active else {
                return;
            };
            if target.local {
                ad.action(&window, Action::Open(target.room));
            } else {
                ad.action(
                    &window,
                    Action::ShowVoicePerson {
                        room: target.room,
                        user: target.user,
                    },
                );
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_hide_stream_preview_changed(move |hide| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut ad = adapter.borrow_mut();
            ad.layout.hide_stream_preview = hide;
            window.set_hide_stream_preview(hide);
            ad.layout.write(&ad.root);
            #[cfg(feature = "discord")]
            yapfast_core::stream_worker::set_hide_stream_preview(hide);
            if ad.app.state.voice.active() {
                ad.action(
                    &window,
                    Action::Voice(yapfast_core::voice::Command::HideStreamPreview(hide)),
                );
            }
            if ad.stream_preview_active.as_ref().is_some_and(|t| t.local) {
                ad.show_stream_preview(&window);
            }
        });
    }
    bind!(on_close_role, Action::CloseRole);
    bind!(on_close_new_dm, Action::CloseNewDm);
    bind!(on_more_results, Action::MoreResults);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search_here(move || {
            let Some(window) = weak.upgrade() else { return };
            let active = {
                let ad = adapter.borrow();
                ad.app
                    .state
                    .search
                    .as_ref()
                    .filter(|_| ad.app.state.search_place().is_some())
                    .map(|search| (search.query.clone(), search.bindings.clone()))
            };
            if let Some((query, bindings)) = active {
                window.set_search_text(query.into());
                window.set_search_dropdown_open(false);
                {
                    let mut ad = adapter.borrow_mut();
                    ad.search_bindings = bindings;
                    ad.models.search_filter_suggestions.set_vec(Vec::new());
                }
                adapter.borrow_mut().action(&window, Action::SearchHere);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search_start_at(move |position| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SearchStartAt(position.into()));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search_go_page(move |page| {
            if let Some(window) = weak.upgrade()
                && page > 0
            {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SearchPage(page as u32));
            }
        });
    }
    #[cfg(feature = "discord")]
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_remove_search_chip(move |index| {
            let Some(window) = weak.upgrade() else { return };
            if index < 0 {
                return;
            }
            let current = window.get_search_text().to_string();
            let updated =
                yapfast_core::yapfast_discord::search::remove_filter_chip(&current, index as usize);
            window.set_search_text(updated.as_str().into());
            let bindings = {
                let mut ad = adapter.borrow_mut();
                super::search::prune_search_bindings(&updated, &mut ad.search_bindings);
                ad.search_bindings.clone()
            };
            adapter.borrow_mut().action(
                &window,
                Action::SearchWithBindings {
                    query: updated,
                    bindings,
                },
            );
        });
    }
    bind!(on_open_add_people, Action::OpenAddPeople);
    bind!(on_confirm_add_people, Action::AddPeople);
    bind!(on_close_add_people, Action::CloseAddPeople);
    bind_item!(on_choose_person, Action::ChoosePerson);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search(move |text| {
            let Some(window) = weak.upgrade() else { return };
            let query = text.to_string();
            let bindings = {
                let mut ad = adapter.borrow_mut();
                super::search::prune_search_bindings(&query, &mut ad.search_bindings);
                ad.search_bindings.clone()
            };
            adapter
                .borrow_mut()
                .action(&window, Action::SearchWithBindings { query, bindings });
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_close_search(move || {
            let Some(window) = weak.upgrade() else { return };
            window.set_search_text(SharedString::default());
            window.set_search_dropdown_open(false);
            let mut ad = adapter.borrow_mut();
            ad.search_bindings.clear();
            ad.models.search_filter_suggestions.set_vec(Vec::new());
            ad.action(&window, Action::CloseSearch);
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_members_viewport_changed(move |top, bottom| {
            let Some(window) = weak.upgrade() else { return };
            let start = usize::try_from(top.max(0)).unwrap_or(0);
            let end = usize::try_from(bottom.max(top).max(0)).unwrap_or(start);
            adapter
                .borrow_mut()
                .action(&window, Action::MembersViewport { start, end });
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search_viewport_changed(move |top, bottom| {
            let Some(window) = weak.upgrade() else { return };
            let start = usize::try_from(top.max(0)).unwrap_or(0);
            let end = usize::try_from(bottom.max(top).max(0) + 1).unwrap_or(start + 1);
            let action = {
                let mut ad = adapter.borrow_mut();
                let Some(search) = &ad.app.state.search else {
                    return;
                };
                if search.results.is_empty() {
                    return;
                }
                let max_end = end.min(search.results.len());
                let clamped_start = start.min(max_end);
                let key = (
                    search.generation,
                    search.page_revision,
                    clamped_start,
                    max_end,
                );
                if ad.search_viewport_sent == Some(key) {
                    return;
                }
                ad.search_viewport_sent = Some(key);
                Action::SearchViewport {
                    start: clamped_start,
                    end: max_end,
                }
            };
            adapter.borrow_mut().action(&window, action);
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_search_input_edited(move |text| {
            if let Some(window) = weak.upgrade() {
                let (remote_query, missing_avatars) = {
                    let mut adapter = adapter.borrow_mut();
                    let adapter = &mut *adapter;
                    super::search::prune_search_bindings(&text, &mut adapter.search_bindings);
                    let role_colors = adapter.layout.role_colors().search_pins_peek();
                    let caret = super::search::caret_chars(&text, window.get_search_caret_byte());
                    let suggestions = super::search::compute_search_suggestions_at(
                        &adapter.app.state,
                        &text,
                        caret,
                        &mut adapter.pictures,
                        role_colors,
                    );
                    let missing =
                        super::search::missing_suggestion_avatars(&adapter.app.state, &suggestions);
                    adapter
                        .models
                        .search_filter_suggestions
                        .set_vec(suggestions);
                    // Never auto-highlight row 0 on typing so Enter submits plain queries.
                    window.set_search_suggestion_index(-1);
                    let in_server = matches!(
                        adapter.app.state.navigation,
                        yapfast_core::application::Navigation::Server(_)
                    );
                    window.set_search_can_tab_complete(super::search::can_tab_complete_at(
                        &text, caret, in_server,
                    ));
                    let remote = super::search::active_person_filter_query_at(&text, caret)
                        .filter(|(_, q)| !q.is_empty())
                        .map(|(_, q)| q.to_owned());
                    (remote, missing)
                };
                if !missing_avatars.is_empty() {
                    adapter
                        .borrow_mut()
                        .action(&window, Action::LoadPictures(missing_avatars));
                }
                if let Some(query) = remote_query {
                    adapter
                        .borrow_mut()
                        .action(&window, Action::SearchFilterMembers(query));
                }
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_choose_search_suggestion(move |index| {
            if let Some(window) = weak.upgrade() {
                let missing_avatars = {
                    let mut adapter = adapter.borrow_mut();
                    let adapter = &mut *adapter;
                    let index = index as usize;
                    let current_query = window.get_search_text();
                    let item = adapter.models.search_filter_suggestions.row_data(index);
                    if let Some(item) = item {
                        let caret = super::search::caret_chars(
                            &current_query,
                            window.get_search_caret_byte(),
                        );
                        let (new_query, next) = super::search::apply_search_suggestion_at(
                            &current_query,
                            caret,
                            item.kind,
                            &item.token,
                            &item.label,
                        );
                        if item.kind == 1 && !item.user_id.is_empty() {
                            let filter =
                                super::search::active_person_filter_query_at(&current_query, caret)
                                    .map_or_else(
                                        || {
                                            if item.token.starts_with("mentions:") {
                                                yapfast_core::chat::SearchUserFilter::Mentions
                                            } else {
                                                yapfast_core::chat::SearchUserFilter::From
                                            }
                                        },
                                        |(key, _)| key,
                                    );
                            let norm =
                                super::search::normalized_binding_token(&item.token, &item.label);
                            adapter
                                .search_bindings
                                .retain(|b| !(b.filter == filter && b.token == norm));
                            super::search::prune_search_bindings(
                                &new_query,
                                &mut adapter.search_bindings,
                            );
                            adapter
                                .search_bindings
                                .push(yapfast_core::chat::SearchUserBinding {
                                    filter,
                                    token: norm,
                                    user_id: item.user_id.into(),
                                });
                        } else {
                            super::search::prune_search_bindings(
                                &new_query,
                                &mut adapter.search_bindings,
                            );
                        }
                        window.set_search_text(new_query.as_str().into());
                        let byte =
                            i32::try_from(super::search::char_offset_to_byte(&new_query, next))
                                .unwrap_or(i32::MAX);
                        window.set_search_caret_byte(byte);
                        window.set_search_suggestion_caret(byte);
                        window.set_search_suggestion_edit(
                            window.get_search_suggestion_edit().wrapping_add(1),
                        );
                        let role_colors = adapter.layout.role_colors().search_pins_peek();
                        let next_suggestions = super::search::compute_search_suggestions_at(
                            &adapter.app.state,
                            &new_query,
                            next,
                            &mut adapter.pictures,
                            role_colors,
                        );
                        let missing = super::search::missing_suggestion_avatars(
                            &adapter.app.state,
                            &next_suggestions,
                        );
                        adapter
                            .models
                            .search_filter_suggestions
                            .set_vec(next_suggestions);
                        window.set_search_suggestion_index(-1);
                        let in_server = matches!(
                            adapter.app.state.navigation,
                            yapfast_core::application::Navigation::Server(_)
                        );
                        window.set_search_can_tab_complete(super::search::can_tab_complete_at(
                            &new_query, next, in_server,
                        ));
                        window.set_search_dropdown_open(
                            !new_query.ends_with(' ')
                                && adapter.models.search_filter_suggestions.row_count() > 0,
                        );
                        missing
                    } else {
                        Vec::new()
                    }
                };
                if !missing_avatars.is_empty() {
                    adapter
                        .borrow_mut()
                        .action(&window, Action::LoadPictures(missing_avatars));
                }
            }
        });
    }
    {
        let adapter = adapter.clone();
        window.on_close_search_dropdown(move || {
            let adapter = adapter.borrow();
            adapter.models.search_filter_suggestions.set_vec(Vec::new());
        });
    }
    bind_item!(on_search_threads, Action::SearchThreads);
    bind!(on_more_threads, Action::MoreThreads);
    bind!(on_create_thread, Action::CreateThread);
    bind!(on_close_new_thread, Action::CloseNewThread);
    bind!(on_leave_new_thread, Action::LeaveNewThread);
    bind!(on_stay_in_new_thread, Action::StayInNewThread);
    bind!(on_new_post, Action::NewPost);
    bind!(on_create_post, Action::CreatePost);
    bind!(on_close_post, Action::CloseNewPost);
    bind!(on_leave_post, Action::LeaveNewPost);
    bind!(on_stay_post, Action::StayInNewPost);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_show_pins(move |shown| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ShowPins(shown));
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_show_threads(move |shown| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::ShowThreads(shown));
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_new_thread(move |item, from| {
            use yapfast_core::application::ThreadFrom;
            let from = match from.as_str() {
                "message" => ThreadFrom::Message,
                "list" => ThreadFrom::List,
                "list-empty" => ThreadFrom::ListEmpty,
                _ => ThreadFrom::PlusButton,
            };
            let message = (!item.is_empty()).then(|| item.to_string());
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::NewThread { message, from });
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_new_thread_name_edited(move |name| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::WriteNewThread {
                        name: Some(name.into()),
                        body: None,
                    },
                );
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_new_thread_body_edited(move |body| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::WriteNewThread {
                        name: None,
                        body: Some(body.into()),
                    },
                );
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_post_title_edited(move |title| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::WriteNewPost {
                        title: Some(title.into()),
                        body: None,
                    },
                );
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_post_body_edited(move |body| {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(
                    &window,
                    Action::WriteNewPost {
                        title: None,
                        body: Some(body.into()),
                    },
                );
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_toggle_post_tag(move |tag| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::TogglePostTag(tag.into()));
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_set_thread_private(move |private| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SetThreadPrivate(private));
            }
        });
    }
    {
        // As Discord's: a click shows the thread in place of its channel,
        // and Shift-click beside it.
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_open_listed_thread(move |room, beside| {
            if let Some(window) = weak.upgrade() {
                let action = match beside {
                    true => Action::OpenAside(room.into()),
                    false => Action::Open(room.into()),
                };
                adapter.borrow_mut().action(&window, action);
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_search_posts(move |query| {
            if let Some(window) = weak.upgrade() {
                adapter
                    .borrow_mut()
                    .action(&window, Action::SearchPosts(query.into()));
            }
        });
    }
    {
        let (adapter, weak) = (adapter.clone(), window.as_weak());
        window.on_more_posts(move || {
            if let Some(window) = weak.upgrade() {
                adapter.borrow_mut().action(&window, Action::MorePosts);
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_add_people_search(move || {
            if let Some(window) = weak.upgrade() {
                let query = window.get_add_people_query().to_string();
                adapter
                    .borrow_mut()
                    .action(&window, Action::AddPeopleQuery(query));
            }
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_new_dm_search(move || {
        if let Some(window) = weak.upgrade() {
            let query = window.get_new_dm_query().to_string();
            state
                .borrow_mut()
                .action(&window, Action::NewDmQuery(query));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_start_dm(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let contact = usize::try_from(index).ok().and_then(|index| {
            adapter
                .app
                .state
                .new_dm
                .as_ref()
                .and_then(|new_dm| new_dm.people().nth(index).cloned())
        });
        if let Some(contact) = contact {
            adapter.action(&window, Action::StartDm(contact));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_forward_search(move || {
        if let Some(window) = weak.upgrade() {
            let query = window.get_forward_query().into();
            state
                .borrow_mut()
                .action(&window, Action::SearchForward(query));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    // The emoji per row the grid last took, so a width that leaves the columns
    // alone does not build it again.
    let columns_shown: Rc<Cell<usize>> = Rc::new(Cell::new(0));
    let shown = columns_shown.clone();
    window.on_emoji_search(move |query| {
        let Some(window) = weak.upgrade() else { return };
        let columns = emoji::columns(window.get_emoji_panel_width());
        shown.set(columns);
        // A grid built for a search starts at its top.
        state.borrow_mut().emoji_grid.viewport.0 = 0.0;
        show_emoji(&state, &window, &query, columns);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_emoji_reflow(move || {
        let Some(window) = weak.upgrade() else { return };
        let columns = emoji::columns(window.get_emoji_panel_width());
        // A closed picker has no grid to lay out, and builds it as it opens.
        if columns == columns_shown.get() || state.borrow().models.emoji_rows.row_count() == 0 {
            return;
        }
        columns_shown.set(columns);
        // The grid keeps what is being searched for, laid out again, and the
        // rows where it is scrolled to take their pictures: a wider grid puts
        // emoji in them that were a row below the last time.
        show_emoji(&state, &window, &window.get_emoji_query(), columns);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    // The grid went, and its next opening builds it again: its cells and their
    // pictures can go, and those held for them, the custom emoji ones once there
    // were more than a wide grid shows, since the disk cache has them. glibc would
    // keep what that frees, so it's handed back once the grid's items have gone.
    window.on_emoji_picker_closed(move || {
        let Some(window) = weak.upgrade() else { return };
        custom_emoji::forget_images();
        crate::twemoji::forget();
        let mut adapter = state.borrow_mut();
        adapter.emoji_due.stop();
        adapter.animations.hide_picker();
        adapter.run_emoji_animations(&window);
        adapter.models.emoji_rows.set_vec(Vec::new());
        adapter.models.emoji_sections.set_vec(Vec::new());
        adapter.models.emoji_rail.set_vec(Vec::new());
        adapter.emoji_rows_filled = (0, 0);
        adapter.clear_emoji_grid();
        adapter.action(&window, Action::UnloadEmojiPictures);
        let_go_after_picker(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_emoji_scrolled_to(move |scrolled, height| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        // The rows the grid shows, from where each row says it starts: a
        // heading's row is tighter than one of emoji. A scroll within them
        // asks for nothing again.
        let before = adapter.emoji_grid.shown;
        adapter.emoji_grid.viewport = (scrolled, height);
        let (first, last) = adapter.emoji_rows_in_sight();
        if before == (first, last) && adapter.models.emoji_tiles.row_count() > 0 {
            return;
        }
        // What the grid shows, and the rows around it made ready with it, so
        // a row comes into sight drawn rather than making its picture then.
        prepare_emoji_rows(&mut adapter, &window, first, last);
    });
    bind_item!(on_select_reaction, Action::ShowReactors);
    bind!(on_more_reactors, Action::MoreReactors);
    bind_item!(on_remove_reactor, Action::RemoveReactor);
    bind!(on_close_reactions, Action::CloseReactions);
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_hover_reaction(move |item, key| {
            if let Some(window) = weak.upgrade() {
                let hovered = (!key.is_empty()).then(|| (item.into(), key.into()));
                adapter
                    .borrow_mut()
                    .action(&window, Action::HoverReaction(hovered));
            }
        });
    }
    {
        let adapter = adapter.clone();
        let weak = window.as_weak();
        window.on_view_reactions(move |item, key| {
            if let Some(window) = weak.upgrade() {
                let key = (!key.is_empty()).then(|| key.into());
                adapter.borrow_mut().action(
                    &window,
                    Action::ShowReactions {
                        item: item.into(),
                        key,
                    },
                );
            }
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_react(move |item, key| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(
                &window,
                Action::React {
                    item: item.into(),
                    key: key.into(),
                },
            );
        }
    });
    let state = adapter.clone();
    window.on_sidebar_resized(move |width| {
        let mut adapter = state.borrow_mut();
        adapter.layout.sidebar_width = Some(width);
        adapter.layout.write(&adapter.root);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_aside_resized(move |width| {
        let mut adapter = state.borrow_mut();
        adapter.layout.aside_width = Some(width);
        adapter.layout.write(&adapter.root);
        // Its pictures and link previews fit the new width.
        if let Some(window) = weak.upgrade()
            && adapter.app.state.aside.is_some()
        {
            adapter.show_aside(&window);
        }
    });
    let state = adapter.clone();
    window.on_picker_width_chosen(move |width| {
        let mut adapter = state.borrow_mut();
        if adapter.layout.picker_width == Some(width) {
            return;
        }
        adapter.layout.picker_width = Some(width);
        // Drags that end close together write the file once.
        adapter.write_layout_soon();
    });
    let state = adapter.clone();
    window.on_member_list_toggled(move |shown| {
        let mut adapter = state.borrow_mut();
        if adapter.app.state.set_call_member_list(shown) {
            return;
        }
        adapter.layout.members_hidden = !shown;
        adapter.layout.write(&adapter.root);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_profile_panel_toggled(move |shown| {
        let mut adapter = state.borrow_mut();
        adapter.layout.profile_panel_hidden = !shown;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.action(&window, Action::ShowProfilePanel(shown));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_hidden_channels_toggled(move |shown| {
        let mut adapter = state.borrow_mut();
        adapter.layout.show_hidden_channels = shown;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.action(&window, Action::ShowHiddenChannels(shown));
        }
    });
    // Show more or Show less on a long message: only its own rows change,
    // in the timeline and the thread beside it.
    let state = adapter.clone();
    window.on_fold_message(move |item, whole| {
        let mut adapter = state.borrow_mut();
        let key = messages::fold_key(&item);
        if whole {
            adapter.revealed.insert(key);
        } else {
            adapter.revealed.remove(&key);
        }
        let adapter = &mut *adapter;
        for (model, rows) in [
            (&adapter.models.messages, &mut adapter.rows),
            (&adapter.models.aside_messages, &mut adapter.aside_rows),
        ] {
            for (index, row) in rows.iter_mut().enumerate() {
                if row.item == item && row.expanded != whole {
                    row.expanded = whole;
                    model.set_row_data(index, row.clone());
                }
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reveal_attachment(move |item, index| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        adapter.revealed.insert(format!("{item}/a{index}"));
        adapter.restyle = true;
        adapter.refresh(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_link(move |link| {
        // A blocked message shows when asked for.
        if let Some(item) = link.strip_prefix(BLOCKED_LINK) {
            let Some(window) = weak.upgrade() else { return };
            let mut adapter = state.borrow_mut();
            adapter.revealed.insert(format!("{item}/blocked"));
            adapter.restyle = true;
            adapter.refresh(&window);
            return;
        }
        // A spoiler shows what it hides.
        if let Some((item, index)) = spoiler::target(&link) {
            let Some(window) = weak.upgrade() else { return };
            let mut adapter = state.borrow_mut();
            adapter.revealed.insert(format!("{item}/{index}"));
            adapter.restyle = true;
            adapter.refresh(&window);
            return;
        }
        // A pin's notice jumps to the message pinned, or shows the pinned
        // messages.
        if let Some(item) = link.strip_prefix(messages::JUMP_LINK) {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, Action::Jump(item.to_owned()));
            }
            return;
        }
        if link == messages::PINS_LINK {
            if let Some(window) = weak.upgrade() {
                window.invoke_open_pins();
            }
            return;
        }
        // An emoji in a message's text opens its card, below it.
        if let Some(target) = emoji_text::target(&link) {
            let Some(window) = weak.upgrade() else { return };
            if let Some(rect) = i_slint_core::yapfast_selection::clicked_link() {
                window.invoke_anchor_link(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                );
            }
            let mut adapter = state.borrow_mut();
            let Adapter { app, pictures, .. } = &mut *adapter;
            let card = messages::emoji_card_for(app, &target, pictures);
            let server = card.server.to_string();
            window.set_emoji_card(card);
            window.set_emoji_card_open(true);
            // Its server's card shows how many are online, which Discord is
            // asked for and the card builds again with once it answers.
            adapter.emoji_card = Some(target);
            if !server.is_empty() {
                adapter.action(&window, Action::PreviewServer(server));
            }
            return;
        }
        // A mention opens the person's card, or the role's members, beside the
        // mention, or by the pointer when the link's place isn't known.
        let author = link
            .strip_prefix(messages::AUTHOR_LINK)
            .map(|user| mention::Target::User(user.to_owned()));
        if let Some(target) = author.or_else(|| mention::target(&link)) {
            let Some(window) = weak.upgrade() else { return };
            if let Some(rect) = i_slint_core::yapfast_selection::clicked_link() {
                window.invoke_anchor_link(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                );
            }
            let action = match target {
                mention::Target::User(user) => {
                    window.set_profile_at_pointer(true);
                    Action::ShowProfile { user, large: false }
                }
                mention::Target::Role(role) => Action::ShowRole(role),
                // Opens its chat; a voice channel's doesn't join the call.
                mention::Target::Channel(room) => Action::Open(room),
                // As in Discord's client, @everyone and @here open nothing.
                mention::Target::Everyone => return,
            };
            state.borrow_mut().action(&window, action);
            return;
        }
        // Discord's own links open their place here, when Yapfast can show
        // it, and in the browser otherwise. An invite shows its server
        // first and joins only when asked, whatever the text says.
        #[cfg(feature = "discord")]
        if let Some(route) = yapfast_core::discord::discord_route(
            links::masked(&link).unwrap_or(&link),
        )
        .filter(|route| {
            let adapter = state.borrow();
            adapter.app.state.opens_discord_route(route)
                || (adapter.app.state.discord_online
                    && matches!(
                        route,
                        discord::DiscordRoute::Channel { .. }
                            | discord::DiscordRoute::Message { .. }
                    ))
        }) {
            if let Some(window) = weak.upgrade() {
                state
                    .borrow_mut()
                    .action(&window, discord_link_action(&window, route));
            }
            return;
        }
        // A link whose text shows something else asks first.
        if let Some(masked) = links::masked(&link) {
            if let Some(window) = weak.upgrade() {
                window.set_leaving_site(links::host(masked).into());
                window.set_leaving_link(masked.into());
            }
            return;
        }
        open_web_page(&link);
    });
    let weak = window.as_weak();
    window.on_visit_leaving_link(move || {
        let Some(window) = weak.upgrade() else { return };
        open_web_page(&window.get_leaving_link());
        window.set_leaving_link(SharedString::default());
    });
    let weak = window.as_weak();
    window.on_close_leaving_link(move || {
        if let Some(window) = weak.upgrade() {
            window.set_leaving_link(SharedString::default());
        }
    });
    bind!(on_open_manage_accounts, Action::OpenManageAccounts);
    bind!(on_close_manage_accounts, Action::CloseManageAccounts);
    bind!(on_start_add_account, Action::StartAddAccount);
    bind!(on_cancel_add_account, Action::CancelAddAccount);
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_switch_discord_account(move |user_id| {
        #[cfg(feature = "discord")]
        yapfast_core::yapfast_discord::net::reset_connectivity_session();
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::SwitchDiscordAccount(user_id.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_logout_discord_account(move |user_id| {
        #[cfg(feature = "discord")]
        yapfast_core::yapfast_discord::net::reset_connectivity_session();
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::LogoutDiscordAccount(user_id.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_app_icon(move |mode, theme_id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().choose_app_icon(&window, mode, &theme_id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_tray_icon(move |mode, theme_id| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .choose_tray_icon(&window, mode, &theme_id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_tray_uses_app_icon_toggled(move |same| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().set_tray_uses_app_icon(&window, same);
        }
    });
    for (tray, bind_fn) in [
        (
            false,
            YapfastWindow::on_pick_custom_app_icon as fn(&YapfastWindow, _),
        ),
        (
            true,
            YapfastWindow::on_pick_custom_tray_icon as fn(&YapfastWindow, _),
        ),
    ] {
        let state = adapter.clone();
        bind_fn(window, move || {
            let weak = Rc::downgrade(&state);
            state.borrow_mut().dialog(async move {
                let file = rfd::AsyncFileDialog::new()
                    .set_title(if tray {
                        super::i18n::tr("Choose Tray Icon", "Выбор иконки трея")
                    } else {
                        super::i18n::tr("Choose Application Icon", "Выбор иконки приложения")
                    })
                    .add_filter(
                        super::i18n::tr("Icons & Images", "Иконки и изображения"),
                        &["png", "ico", "jpg", "jpeg", "webp"],
                    )
                    .pick_file()
                    .await;
                if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                    let window = adapter.borrow().window.upgrade();
                    if let Some(window) = window {
                        adapter
                            .borrow_mut()
                            .apply_picked_icon(&window, tray, file.path());
                    }
                }
            });
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_ui_theme(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().choose_ui_theme(&window, &id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_theme(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().choose_theme(&window, &id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_new_theme(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().new_theme(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_edit_theme(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().edit_theme(&window, &id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_start_chosen(move |index| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().theme_start_chosen(&window, index);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_colour_edited(move |index, text| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .theme_colour_edited(&window, index, &text);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_dark_toggled(move |dark| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().theme_dark_toggled(&window, dark);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_save_theme(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().save_theme(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_cancel_theme(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().cancel_theme(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_delete_theme(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().delete_theme(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_appearance_opened(move || {
        if let Some(window) = weak.upgrade() {
            let mut ad = state.borrow_mut();
            ad.ensure_appearance_synced(&window);
            ad.ensure_fonts_loaded(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_ui_font(move |index| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().choose_ui_font(&window, index);
        }
    });
    let state = adapter.clone();
    window.on_pick_custom_font(move || {
        let weak = Rc::downgrade(&state);
        state.borrow_mut().dialog(async move {
            let file = rfd::AsyncFileDialog::new()
                .set_title(super::i18n::tr("Choose UI Font", "Выбор шрифта интерфейса"))
                .add_filter(super::i18n::tr("Fonts", "Шрифты"), &["ttf", "otf", "ttc"])
                .pick_file()
                .await;
            if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                let window = adapter.borrow().window.upgrade();
                if let Some(window) = window {
                    adapter
                        .borrow_mut()
                        .apply_picked_font_file(&window, file.path());
                }
            }
        });
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_ui_font(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_ui_font(&window);
        }
    });
    let state = adapter.clone();
    window.on_pick_editor_font(move || pick_editor_media(&state, None));
    let state = adapter.clone();
    window.on_pick_editor_sound(move |slot| pick_editor_media(&state, Some(slot)));
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_editor_font(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_theme_font(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_editor_sound(move |slot| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_theme_sound(&window, slot);
        }
    });
    let state = adapter.clone();
    window.on_play_editor_sound(move |slot| {
        state.borrow_mut().preview_sound_slot(slot, true);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_refresh_marketplace(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow().refresh_marketplace_model(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_marketplace_search(move |query| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().marketplace_search(&window, &query);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_review_marketplace_theme(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().review_marketplace_theme(&window, &id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_close_marketplace_review(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().close_marketplace_review(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_trial_marketplace_theme(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().start_theme_trial(&window, &id);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_keep_theme_trial(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().keep_theme_trial(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_cancel_theme_trial(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().cancel_theme_trial(&window);
        }
    });
    for (from_editor, bind_fn) in [
        (
            false,
            YapfastWindow::on_export_current_theme as fn(&YapfastWindow, _),
        ),
        (
            true,
            YapfastWindow::on_export_editor_theme as fn(&YapfastWindow, _),
        ),
    ] {
        let state = adapter.clone();
        bind_fn(window, move || {
            let weak = Rc::downgrade(&state);
            state.borrow_mut().dialog(async move {
                let file = rfd::AsyncFileDialog::new()
                    .set_title(super::i18n::tr("Export Theme JSON", "Экспорт темы JSON"))
                    .set_file_name("yapfast-theme.json")
                    .add_filter(super::i18n::tr("Theme JSON", "Тема JSON"), &["json"])
                    .save_file()
                    .await;
                if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                    let window = adapter.borrow().window.upgrade();
                    if let Some(window) = window {
                        adapter.borrow_mut().export_theme_to_path(
                            &window,
                            file.path(),
                            from_editor,
                        );
                    }
                }
            });
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_copy_current_theme(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().copy_current_theme_json(&window);
        }
    });
    let state = adapter.clone();
    window.on_import_theme_file(move || {
        let weak = Rc::downgrade(&state);
        state.borrow_mut().dialog(async move {
            let file = rfd::AsyncFileDialog::new()
                .set_title(super::i18n::tr("Import Theme JSON", "Импорт темы JSON"))
                .add_filter(super::i18n::tr("Theme JSON", "Тема JSON"), &["json"])
                .pick_file()
                .await;
            if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                let window = adapter.borrow().window.upgrade();
                if let Some(window) = window {
                    adapter
                        .borrow_mut()
                        .import_theme_from_file(&window, file.path());
                }
            }
        });
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_paste_theme_clipboard(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().paste_theme_clipboard(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_import_theme_from_text(move |raw| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().import_theme_json_str(&window, &raw);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_import_theme_from_url(move |url| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().import_theme_from_url(&window, &url);
        }
    });
    let state = adapter.clone();
    window.on_theme_author_edited(move |text| {
        state.borrow_mut().theme_author_edited(&text);
    });
    let state = adapter.clone();
    window.on_theme_description_edited(move |text| {
        state.borrow_mut().theme_description_edited(&text);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_base_ui_chosen(move |index| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().theme_base_ui_chosen(&window, index);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_style_override_changed(move |pr, cr, br, pg, compact, dividers| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().theme_style_override_changed(
                &window,
                appearance::StyleSliders {
                    panel_radius: pr,
                    card_radius: cr,
                    button_radius: br,
                    panel_gap: pg,
                    compact,
                    dividers,
                },
            );
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_theme_style_overrides(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_theme_style_overrides(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_theme_colour(move |index| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().select_theme_colour(&window, index);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_theme_colour_hsva_changed(move |index, h, s, v, a| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .theme_colour_hsva_changed(&window, index, h, s, v, a);
        }
    });
    let weak = window.as_weak();
    window.on_call_volumes_changed(move || {
        if let Some(window) = weak.upgrade() {
            play_call_volumes(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_preferences_changed(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let layout = &mut adapter.layout;
        let previous_language = layout.language_choice();
        layout.twelve_hour_clock = window.get_twelve_hour_clock();
        layout.clock_seconds = window.get_clock_seconds();
        layout.date_format = Some(window.get_date_format()).filter(|&index| index >= 0);
        layout.apply_date_format();
        layout.language = Some(
            if window.get_language() == 1 {
                "ru"
            } else {
                "en"
            }
            .to_owned(),
        );
        let language = layout.apply_language(&window);
        let language_changed = language != previous_language;
        layout.text_size = Some(window.get_text_size());
        let prev_font_px = layout.effective_message_font_px();
        let raw_font_px = window.get_message_font_px();
        let next_font_px = if raw_font_px >= 12 {
            let clamped = raw_font_px.clamp(12, 24);
            layout.message_font_px = Some(clamped);
            window.set_message_font_px(clamped);
            clamped
        } else {
            layout.message_font_px = None;
            window.set_message_font_px(0);
            0
        };
        let next_scroll = window.get_scroll_speed().clamp(50, 300);
        layout.scroll_speed = Some(next_scroll);
        window.set_scroll_speed(next_scroll);
        SCROLL_SPEED.set(next_scroll);
        layout.sync_reduced_motion = Some(window.get_sync_reduced_motion());
        layout.reduced_motion = Some(window.get_reduced_motion());
        window.set_os_reduced_motion(os_reduced_motion());
        let font_px_changed = next_font_px != prev_font_px;
        layout.link_previews = Some(window.get_link_previews());
        layout.boost_gems = Some(window.get_boost_gems());
        layout.reply_ping = Some(window.get_reply_ping_default());
        layout.strip_tracking = Some(window.get_strip_tracking());
        layout.peek_channels = Some(window.get_peek_channels());
        layout.dm_search_switcher = Some(window.get_dm_search_switcher());
        layout.nameplates = Some(window.get_show_nameplates());
        layout.collapse_long = window.get_collapse_long();
        layout.upload_compression =
            yapfast_core::compress::CompressionMode::from_index(window.get_upload_compression());
        layout.animate = chosen(&ANIMATES, window.get_animate());
        ANIMATE.set(layout.animate);
        layout.read_cosmetics(&window);
        let cosmetics = layout.cosmetics();
        show_motion(&window);
        layout.unmute_on_join = Some(window.get_unmute_on_join());
        layout.deafen_on_join = window.get_deafen_on_join();
        layout.level_voice = Some(window.get_level_voice());
        yapfast_core::leveling::set_enabled(window.get_level_voice());
        layout.noise_suppression = chosen(&SUPPRESSORS, window.get_noise_suppression());
        layout.noise_strength = chosen(&STRENGTHS, window.get_noise_strength());
        yapfast_core::noise::set(layout.noise_suppression);
        yapfast_core::noise::set_strength(layout.noise_strength);
        layout.reduce_room_echo = window.get_dereverb();
        yapfast_core::noise::set_dereverb(layout.reduce_room_echo);
        layout.input_sensitivity = Some(window.get_sensitivity());
        yapfast_core::noise::set_sensitivity(layout.sensitivity() as f32);
        layout.input_mode = chosen(&INPUT_MODES, window.get_input_mode());
        yapfast_core::push_to_talk::set_on(layout.input_mode == InputMode::PushToTalk);
        layout.push_to_talk_release_delay = Some(window.get_talk_delay().max(0) as u32);
        yapfast_core::push_to_talk::set_release_delay(layout.release_delay());
        let ptt_sounds = window.get_ptt_sounds();
        layout.ptt_sounds = Some(ptt_sounds);
        yapfast_core::push_to_talk::set_sounds(ptt_sounds);
        let attenuation = window.get_voice_attenuation().clamp(0, 100) as u32;
        layout.voice_attenuation = attenuation;
        yapfast_core::push_to_talk::set_attenuation(attenuation);
        #[cfg(feature = "discord")]
        let prev_overlay_enabled = layout.voice_overlay_enabled;
        let overlay_enabled = window.get_voice_overlay_enabled();
        let overlay_speaking_only = window.get_voice_overlay_speaking_only();
        let overlay_opacity = window.get_voice_overlay_opacity().clamp(
            i32::from(overlay::MIN_OVERLAY_OPACITY),
            i32::from(overlay::MAX_OVERLAY_OPACITY),
        ) as u8;
        let overlay_scale = window.get_voice_overlay_scale().clamp(
            i32::from(overlay::MIN_OVERLAY_SCALE),
            i32::from(overlay::MAX_OVERLAY_SCALE),
        ) as u16;
        layout.voice_overlay_enabled = overlay_enabled;
        layout.voice_overlay_speaking_only = overlay_speaking_only;
        layout.voice_overlay_opacity = Some(overlay_opacity);
        layout.voice_overlay_scale = Some(overlay_scale);
        layout.microphone_volume = Some(window.get_microphone_volume().clamp(0, 200) as u8);
        layout.speaker_volume = Some(window.get_speaker_volume().clamp(0, 200) as u8);
        play_call_volumes(&window);
        layout.dont_show_typing = Some(window.get_dont_show_typing());
        layout.read_all_notifications_button = window.get_read_all_notifications_button();
        layout.notifications = Some(window.get_notifications());
        layout.notification_text = Some(window.get_notification_text());
        layout.flash_taskbar = Some(window.get_flash_taskbar());
        let prev_taskbar_badge = layout.taskbar_unread_badge.unwrap_or(true);
        let next_taskbar_badge = window.get_taskbar_unread_badge();
        layout.taskbar_unread_badge = Some(next_taskbar_badge);
        layout.sound_set = chosen(&SoundSet::ALL, window.get_sound_set());
        #[cfg(feature = "discord")]
        {
            yapfast_core::ring::set_discord_sound_set(layout.sound_set == SoundSet::Discord);
        }
        layout.sound_volume = Some(window.get_sound_volume().clamp(0, 200) as u8);
        layout.adjust_each_sound = window.get_adjust_each_sound();
        layout.gpu_rendering = window.get_gpu_rendering();
        layout.gpu_encoding = Some(window.get_gpu_encoding());
        layout.enhanced_live_preview = window.get_enhanced_live_preview();
        let prev_hide_stream_preview = layout.hide_stream_preview;
        let next_hide_stream_preview = window.get_hide_stream_preview();
        layout.hide_stream_preview = next_hide_stream_preview;
        let prev_stream_stats = layout.show_stream_stats;
        let next_stream_stats = window.get_show_stream_stats();
        layout.show_stream_stats = next_stream_stats;
        #[cfg(feature = "discord")]
        {
            yapfast_core::stream_worker::set_hardware_encoding(window.get_gpu_encoding());
            yapfast_core::stream_worker::set_enhanced_live_preview(layout.enhanced_live_preview);
            yapfast_core::stream_worker::set_hide_stream_preview(next_hide_stream_preview);
        }
        layout.close_to_tray = Some(window.get_close_to_tray());
        layout.multiple_windows = window.get_multiple_windows();
        layout.developer_mode = window.get_developer_mode();
        layout.start_minimized = window.get_start_minimized();
        adapter.layout.write(&adapter.root);
        if next_hide_stream_preview != prev_hide_stream_preview {
            if adapter.app.state.voice.active() {
                adapter.action(
                    &window,
                    Action::Voice(yapfast_core::voice::Command::HideStreamPreview(
                        next_hide_stream_preview,
                    )),
                );
            }
            if adapter
                .stream_preview_active
                .as_ref()
                .is_some_and(|t| t.local)
            {
                adapter.show_stream_preview(&window);
            }
        }
        #[cfg(feature = "discord")]
        if adapter.layout.sound_set == SoundSet::Discord {
            yapfast_core::sounds::ensure_discord_sounds_cached(
                &adapter.runtime.handle(),
                adapter.root.join("discord-sounds"),
            );
        }
        if font_px_changed {
            adapter.restyle = true;
            adapter.aside_restyle = true;
        }
        if next_taskbar_badge != prev_taskbar_badge {
            adapter.show_title(&window);
        }
        if next_stream_stats != prev_stream_stats {
            adapter.show_voice(&window);
        }
        if !overlay_enabled && adapter.overlay_positioning {
            adapter.overlay_positioning = false;
            window.set_voice_overlay_positioning(false);
        }
        #[cfg(feature = "discord")]
        if overlay_enabled && !prev_overlay_enabled && adapter.app.state.voice.active() {
            yapfast_core::yapfast_discord::game_detection::trigger_scan();
        }
        adapter.sync_overlay(&window);
        adapter.run_emoji_animations(&window);
        adapter.watch_keybinds(&window);
        let start = window.get_start_on_sign_in();
        let minimized = window.get_start_minimized();
        let desired = if !start {
            autostart::Mode::Off
        } else if minimized {
            autostart::Mode::Minimized
        } else {
            autostart::Mode::Window
        };
        if AUTOSTART.get() && desired != autostart::mode() {
            match autostart::set(desired) {
                Ok(()) => {
                    tracing::info!(?desired, "starting at sign-in changed");
                    window.set_autostart_note(super::autostart_hint(true));
                }
                Err(error) => {
                    tracing::warn!(%error, "could not change starting at sign-in");
                    let current = autostart::mode();
                    window.set_start_on_sign_in(current != autostart::Mode::Off);
                    if current != autostart::Mode::Off {
                        window.set_start_minimized(current == autostart::Mode::Minimized);
                    }
                    window.set_autostart_note(
                        format!(
                            "{}: {error}",
                            super::i18n::tr(
                                "Could not update sign-in startup",
                                "Не удалось изменить автозапуск при входе"
                            )
                        )
                        .into(),
                    );
                }
            }
        } else if AUTOSTART.get() {
            window.set_autostart_note(super::autostart_hint(true));
        }
        let discord_links = window.get_discord_links();
        if PROTOCOL.get() && discord_links != crate::protocol::discord_enabled(&adapter.root) {
            match crate::protocol::set_discord_enabled(&adapter.root, discord_links) {
                Ok(()) => tracing::info!(discord_links, "Discord link handling changed"),
                Err(error) => {
                    tracing::warn!(%error, "could not change Discord link handling");
                    window.set_discord_links(!discord_links);
                }
            }
        }
        let (reply_ping, strip_tracking) =
            (window.get_reply_ping_default(), window.get_strip_tracking());
        adapter.app.dispatch(Action::ReplyPing(reply_ping));
        adapter.app.dispatch(Action::StripTracking(strip_tracking));
        if !window.get_peek_channels() {
            adapter.peek_due.stop();
            adapter.peek_pending = None;
            let _ = adapter.app.dispatch(Action::ClosePeek);
            adapter.show_peek(&window);
        }
        if window.get_dm_search_switcher() && !window.get_filter().is_empty() {
            window.set_filter(SharedString::default());
            adapter.show_sidebar(&window);
        }
        adapter
            .app
            .dispatch(Action::HideNameplates(!window.get_show_nameplates()));
        adapter.restyle = true;
        if language_changed {
            window.set_ui_themes(theme::ui_theme_cards());
            window.set_themes(theme::cards(&adapter.layout.custom_themes));
            adapter.sync_font_ui_state(&window);
            adapter.sync_editor_base_options(&window);
            adapter.refresh_marketplace_model(&window);
            window.set_custom_sounds(adapter.custom_sounds.rows(&adapter.root));
            window.set_autostart_note(super::autostart_hint(AUTOSTART.get()));
            window.set_voice_udp_prime_error(
                super::apply_network_prime(&adapter.layout)
                    .err()
                    .unwrap_or_default()
                    .into(),
            );
            window.set_network_proxy_error(
                super::validate_proxy_text(&window.get_network_proxy())
                    .err()
                    .unwrap_or_default()
                    .into(),
            );
            super::sync_network_connectivity_ui(
                &window,
                &adapter.layout,
                &adapter.active_proxy,
                window.get_discord_bypass_reconnect_needed(),
            );
            adapter.show_title(&window);
            adapter.show_account(&window);
            adapter.show_sidebar(&window);
        }
        if !adapter.layout.better_animations
            || adapter.layout.animate == Animate::Never
            || if window.get_nav_motion_direction() == 1 {
                adapter.layout.anim.workspace_style == 0
            } else {
                adapter.layout.anim.switch_style == 0
            }
        {
            adapter.cancel_nav_transition(&window);
        }
        // It refreshes the window, and asks for what the profile switches
        // may now show.
        adapter.action(&window, Action::SetCosmetics(cosmetics));
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_discord_bypass_changed(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let next = super::DiscordBypassSetting::from_index(index);
        let changed = adapter.layout.discord_bypass != next;
        adapter.layout.discord_bypass = next;
        super::apply_network_bypass(&adapter.layout);
        if changed {
            adapter.write_layout_soon();
        }
        let reconnect_needed = changed && adapter.backend.is_some();
        super::sync_network_connectivity_ui(
            &window,
            &adapter.layout,
            &adapter.active_proxy,
            reconnect_needed,
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_discord_bypass_refresh(move || {
        let Some(window) = weak.upgrade() else { return };
        let adapter = state.borrow();
        super::sync_network_connectivity_ui(
            &window,
            &adapter.layout,
            &adapter.active_proxy,
            window.get_discord_bypass_reconnect_needed(),
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_discord_bypass_retry(move || {
        let Some(window) = weak.upgrade() else { return };
        #[cfg(feature = "discord")]
        yapfast_core::yapfast_discord::net::reset_connectivity_session();
        let adapter = state.borrow();
        #[cfg(feature = "discord")]
        if let Some(backend) = adapter.backend.as_ref() {
            let _ = backend.send(Command::Discord(
                yapfast_core::chat::DiscordCommand::Reconnect,
            ));
        }
        super::sync_network_connectivity_ui(&window, &adapter.layout, &adapter.active_proxy, false);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_network_prime_changed(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        adapter.layout.voice_udp_prime = window.get_voice_udp_prime();
        let packets = window.get_voice_udp_prime_packets();
        adapter.layout.voice_udp_prime_packets = Some(packets.trim().to_owned());
        let first = window.get_voice_udp_prime_first_packet();
        let first_trimmed = first.trim();
        adapter.layout.voice_udp_prime_first_packet =
            (!first_trimmed.is_empty()).then(|| first_trimmed.to_owned());
        adapter.layout.voice_udp_prime_delay_ms =
            Some(window.get_voice_udp_prime_delay_ms().clamp(0, 500) as u32);
        let err = super::apply_network_prime(&adapter.layout)
            .err()
            .unwrap_or_default();
        window.set_voice_udp_prime_error(err.into());
        super::sync_network_connectivity_ui(
            &window,
            &adapter.layout,
            &adapter.active_proxy,
            window.get_discord_bypass_reconnect_needed(),
        );
        adapter.write_layout_soon();
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_network_proxy_changed(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let raw = window.get_network_proxy();
        let trimmed = raw.trim();
        match super::validate_proxy_text(trimmed) {
            Ok(()) => {
                window.set_network_proxy_error(SharedString::default());
                adapter.layout.network_proxy = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                adapter.write_layout_soon();
            }
            Err(err) => {
                window.set_network_proxy_error(err.into());
            }
        }
        super::sync_proxy_restart_flag(&window, &adapter.layout, &adapter.active_proxy);
        super::sync_network_connectivity_ui(
            &window,
            &adapter.layout,
            &adapter.active_proxy,
            window.get_discord_bypass_reconnect_needed(),
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_each_sound_changed(move |index, percent| {
        let Some((row, &sound)) = usize::try_from(index)
            .ok()
            .and_then(|row| Some((row, Sound::ALL.get(row)?)))
        else {
            return;
        };
        // The sliders show the list again when they next appear.
        if let Some(window) = weak.upgrade() {
            window.get_each_sound().set_row_data(row, percent);
        }
        let mut adapter = state.borrow_mut();
        let percent = percent.clamp(0, 100) as u8;
        if percent == 100 {
            adapter.layout.each_sound.remove(&sound);
        } else {
            adapter.layout.each_sound.insert(sound, percent);
        }
        adapter.layout.write(&adapter.root);
    });
    let state = adapter.clone();
    window.on_play_sound(move |index| {
        if let Some(&sound) = usize::try_from(index)
            .ok()
            .and_then(|index| Sound::ALL.get(index))
        {
            state.borrow().play(sound);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_custom_sound_set_toggled(move |on| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().toggle_custom_sound_set(&window, on);
        }
    });
    let state = adapter.clone();
    window.on_import_custom_sound_folder(move || {
        let weak = Rc::downgrade(&state);
        state.borrow_mut().dialog(async move {
            let folder = rfd::AsyncFileDialog::new()
                .set_title(super::i18n::tr(
                    "Import Custom Sounds Folder",
                    "Импорт папки со звуками",
                ))
                .pick_folder()
                .await;
            if let (Some(folder), Some(adapter)) = (folder, weak.upgrade()) {
                let window = adapter.borrow().window.upgrade();
                if let Some(window) = window {
                    adapter
                        .borrow_mut()
                        .apply_picked_custom_sound_folder(&window, folder.path());
                }
            }
        });
    });
    let state = adapter.clone();
    window.on_pick_custom_sound_slot(move |index| {
        let weak = Rc::downgrade(&state);
        state.borrow_mut().dialog(async move {
            let file = rfd::AsyncFileDialog::new()
                .set_title(super::i18n::tr("Choose Custom Sound", "Выбор звука"))
                .add_filter(
                    super::i18n::tr("Audio", "Аудио"),
                    &["wav", "ogg", "opus", "mp3", "flac"],
                )
                .pick_file()
                .await;
            if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                let window = adapter.borrow().window.upgrade();
                if let Some(window) = window {
                    adapter
                        .borrow_mut()
                        .apply_picked_custom_sound(&window, index, file.path());
                }
            }
        });
    });
    let state = adapter.clone();
    window.on_play_custom_sound_slot(move |index| {
        state.borrow_mut().play_custom_sound_slot(index);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_custom_sound_slot(move |index| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_custom_sound_slot(&window, index);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reset_all_custom_sounds(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().reset_all_custom_sounds(&window);
        }
    });
    let state = adapter.clone();
    window.on_surface_slot(move |id, watched, opening| {
        let mut ad = state.borrow_mut();
        if opening {
            ad.surface = Some(super::tiles::Surface::new(
                &ad.app.state.voice,
                &id,
                watched,
            ));
        }
        let voice = &ad.app.state.voice;
        if !ad.surface.as_ref().is_some_and(|s| s.alive(voice, &id)) {
            return -1;
        }
        let stage = Stage {
            participants: &voice.participants,
            sharing: voice.sharing.is_some(),
            watching: &voice.watching,
            include_unwatched_streams: voice
                .room
                .as_deref()
                .and_then(|id| ad.app.state.rooms.iter().find(|r| r.id == id))
                .is_some_and(|r| r.direct && r.capabilities.dm_calls),
        };
        let focus = if id == "__local__" {
            super::tiles::Focus::OwnScreen
        } else {
            super::tiles::Focus::Stream(id.to_string())
        };
        stage.slot(&focus).map_or(-1, |i| i as i32)
    });
    window.on_volume_of(|person, stream| {
        let kind = if stream {
            yapfast_core::volume::Kind::Stream
        } else {
            yapfast_core::volume::Kind::Voice
        };
        let max_slider = yapfast_core::volume::effective_max_slider();
        (yapfast_core::volume::to_slider(yapfast_core::volume::get(kind, &person)).round() as i32)
            .clamp(0, max_slider)
    });
    let state = adapter.clone();
    window.on_volume_changed(move |person, stream, value, done| {
        let kind = if stream {
            yapfast_core::volume::Kind::Stream
        } else {
            yapfast_core::volume::Kind::Voice
        };
        let value = value.clamp(0, yapfast_core::volume::effective_max_slider());
        // Within a step of the default is the default, as Discord snaps it.
        let default = kind.default_gain();
        let volume = if (value as f32 - yapfast_core::volume::to_slider(default)).abs() < 1.0 {
            default
        } else {
            yapfast_core::volume::from_slider(value as f32)
        };
        yapfast_core::volume::set(kind, &person, volume);
        // The drag's last step is remembered, rather than every one.
        if done {
            let mut adapter = state.borrow_mut();
            let volumes = if stream {
                &mut adapter.layout.stream_volumes
            } else {
                &mut adapter.layout.volumes
            };
            if volume == default {
                volumes.remove(person.as_str());
            } else {
                volumes.insert(person.into(), volume);
            }
            adapter.layout.write(&adapter.root);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_activity_cards_hidden_toggled(move |hidden| {
        let mut adapter = state.borrow_mut();
        adapter.layout.activity_cards_hidden = hidden;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.action(&window, Action::ActivityCardsHidden(hidden));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_skip_call_prompt_toggled(move |skip| {
        let mut adapter = state.borrow_mut();
        adapter.layout.skip_call_prompt = skip;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.action(&window, Action::SkipCallPrompt(skip));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_hide_blocked_toggled(move |hide| {
        let mut adapter = state.borrow_mut();
        adapter.layout.hide_blocked = hide;
        if hide {
            adapter.layout.show_blocked = false;
        }
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_hide_blocked(hide);
            if hide {
                window.set_show_blocked(false);
            }
            adapter.restyle = true;
            adapter.aside_restyle = true;
            adapter.action(&window, Action::HideBlocked(hide));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_blocked_toggled(move |show| {
        let mut adapter = state.borrow_mut();
        adapter.layout.show_blocked = show;
        if show {
            adapter.layout.hide_blocked = false;
        }
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_show_blocked(show);
            if show {
                window.set_hide_blocked(false);
            }
            adapter.restyle = true;
            adapter.aside_restyle = true;
            adapter.action(&window, Action::ShowBlocked(show));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_hide_voice_activity_toggled(move |hide| {
        let mut adapter = state.borrow_mut();
        adapter.layout.hide_voice_activity = hide;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_hide_voice_activity(hide);
            adapter.show_sidebar(&window);
        }
    });
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_streamer_mode_toggled(move |on| {
            let mut adapter = state.borrow_mut();
            adapter.layout.streamer_mode = on;
            adapter.layout.write(&adapter.root);
            if let Some(window) = weak.upgrade() {
                window.set_streamer_mode(on);
                adapter.sync_streamer_mode(&window);
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_streamer_mode_auto_obs_toggled(move |on| {
            let mut adapter = state.borrow_mut();
            adapter.layout.streamer_mode_auto_obs = on;
            adapter.layout.write(&adapter.root);
            if let Some(window) = weak.upgrade() {
                window.set_streamer_mode_auto_obs(on);
                adapter.sync_streamer_mode(&window);
            }
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_role_colors_everywhere_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.set_role_colors_everywhere(on);
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.layout.apply_role_colors(&window);
            invalidate_role_color_caches(&mut adapter);
            adapter.refresh(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_role_colors_changed(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let mut adapter = state.borrow_mut();
        adapter.layout.read_role_colors(&window);
        adapter.layout.write(&adapter.root);
        invalidate_role_color_caches(&mut adapter);
        adapter.refresh(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_message_logger_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.message_logger = on;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_message_logger(on);
            adapter.action(&window, Action::SetMessageLogger(on));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_member_count_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.member_count_plugin = Some(on);
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_member_count_plugin(on);
            adapter.show_member_counts(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_auto_update_toggled(move |on| {
        let preview = {
            let mut adapter = state.borrow_mut();
            adapter.layout.auto_update = on;
            adapter.layout.write(&adapter.root);
            if let Some(window) = weak.upgrade() {
                window.set_auto_update(on);
            }
            adapter.app.state.preview
        };
        super::updater::sync_periodic_timer(&state, &weak, preview);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_check_for_updates(move || {
        super::updater::start_check(&state, &weak, true);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_install_update(move || {
        super::updater::start_install(&state, &weak);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_cancel_update_download(move || {
        super::updater::cancel_download(&state, &weak);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_skip_update_version(move || {
        super::updater::skip_version(&state, &weak);
    });
    let state = adapter.clone();
    window.on_open_update_release(move || {
        super::updater::view_release(&state);
    });
    let weak = window.as_weak();
    window.on_copy_app_version(move || {
        super::updater::copy_version(&weak);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_extended_volume_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.extended_volume_plugin = on;
        adapter.layout.write(&adapter.root);
        yapfast_core::volume::set_extended(on);
        if let Some(window) = weak.upgrade() {
            window.set_extended_volume_plugin(on);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_fake_deafen_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.fake_deafen_plugin = Some(on);
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_fake_deafen_plugin(on);
            adapter.action(&window, Action::SetFakeDeafenPlugin(on));
            adapter.show_voice(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_instant_replay_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        if on && !adapter.layout.instant_replay_plugin && !adapter.layout.media_fx.call.chosen {
            let call = &mut adapter.layout.media_fx.call;
            call.chosen = true;
            call.mic = true;
            call.people = true;
            call.game = true;
            if let Some(window) = weak.upgrade() {
                super::media_fx::show(&window, adapter.layout.media_fx);
            }
        }
        adapter.layout.instant_replay_plugin = on;
        adapter.layout.write(&adapter.root);
        #[cfg(feature = "discord")]
        yapfast_core::stream_worker::set_instant_replay(on);
        adapter.popout.set_can_save_clip(on);
        if let Some(window) = weak.upgrade() {
            window.set_instant_replay_plugin(on);
            adapter.action(
                &window,
                Action::Voice(yapfast_core::voice::Command::SetInstantReplay(on)),
            );
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_tabs_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.tabs_plugin = on;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_tabs_plugin(on);
            if on {
                let Adapter { tabs, app, .. } = &mut *adapter;
                tabs.enable(app);
                adapter.push_tabs(&window);
                adapter.schedule_tab_idle_timer(&window);
            } else {
                let Adapter { tabs, app, .. } = &mut *adapter;
                tabs.disable(app);
                adapter.tab_idle_deadline = None;
                adapter.tab_idle_timer.stop();
                update_model(&adapter.models.open_tabs, Vec::new());
                window.set_active_tab_index(-1);
                window.set_can_go_back(adapter.app.state.can_go_back());
                window.set_can_go_forward(adapter.app.state.can_go_forward());
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_activate_tab(move |idx| {
        if let Some(window) = weak.upgrade()
            && idx >= 0
        {
            state.borrow_mut().activate_tab(&window, idx as usize);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_close_tab(move |idx| {
        if let Some(window) = weak.upgrade()
            && idx >= 0
        {
            state.borrow_mut().close_tab(&window, idx as usize);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_new_tab(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().open_new_friends_tab(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reorder_tab(move |from, to| {
        if let Some(window) = weak.upgrade()
            && from >= 0
            && to >= 0
        {
            let mut adapter = state.borrow_mut();
            if adapter.tabs.reorder(from as usize, to as usize) {
                adapter.push_tabs(&window);
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_in_new_tab(move |id| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            if !adapter.layout.tabs_plugin {
                return;
            }
            let dest = super::tabs::TabManager::destination_from_id(&adapter.app, id.as_str());
            adapter.open_background_tab(&window, dest);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_server_in_new_tab(move |id| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            if !adapter.layout.tabs_plugin {
                return;
            }
            let dest = super::tabs::TabDestination::Server(id.to_string());
            adapter.open_background_tab(&window, dest);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_translator_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.translator_plugin = on;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_translator_plugin(on);
            adapter.action(&window, Action::SetTranslatorPlugin(on));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_chat_export_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.chat_export_plugin = on;
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            window.set_chat_export_plugin(on);
            adapter.action(&window, Action::SetChatExportPlugin(on));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_custom_activity_plugin_toggled(move |on| {
        let mut adapter = state.borrow_mut();
        adapter.layout.custom_activity_plugin = on;
        adapter.layout.write(&adapter.root);
        let custom = on.then(|| adapter.layout.custom_activity.clone());
        adapter.activity_manager.set_custom_activity(custom);
        if let Some(window) = weak.upgrade() {
            window.set_custom_activity_plugin(on);
            games::refresh_game_activity(&mut adapter, &window);
            adapter.refresh_own_activity(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_clear_logger(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(&window, Action::ClearMessageLog);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_view_edit_history(move |item| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::ViewEditHistory(item.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_close_edit_history(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(&window, Action::CloseEditHistory);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_hide_deleted_message(move |item| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::HideDeletedMessage(item.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_hide_all_deleted_messages(move || {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::HideAllDeletedMessages);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_idle_toggled(move |shown| {
        let mut adapter = state.borrow_mut();
        adapter.layout.show_idle = Some(shown);
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.idle_setting_changed(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_sync_discord_reads_toggled(move |sync| {
        let mut adapter = state.borrow_mut();
        adapter.layout.sync_discord_reads = Some(sync);
        adapter.layout.write(&adapter.root);
        if let Some(window) = weak.upgrade() {
            adapter.action(&window, Action::SyncDiscordReads(sync));
        }
    });
    // The channel's composer and the thread beside's pick files alike.
    let pick = |state: Rc<RefCell<Adapter>>, aside: bool| {
        move || {
            let weak = Rc::downgrade(&state);
            state.borrow_mut().dialog(async move {
                let files = rfd::AsyncFileDialog::new()
                    .set_title(super::i18n::tr("Attach files", "Прикрепить файлы"))
                    .pick_files()
                    .await;
                if let (Some(files), Some(adapter)) = (files, weak.upgrade()) {
                    let window = adapter.borrow().window.upgrade();
                    if let Some(window) = window {
                        let paths = files.iter().map(|file| file.path().to_owned()).collect();
                        adapter
                            .borrow_mut()
                            .stage_or_compress(&window, paths, aside);
                    }
                }
            });
        }
    };
    window.on_attach(pick(adapter.clone(), false));
    window.on_aside_attach(pick(adapter.clone(), true));
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_confirm_compression(move || {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().confirm_compression_prompt(&window);
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_dismiss_compression(move || {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().dismiss_compression_prompt(&window);
            }
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_cancel_compression(move || {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().cancel_compression(&window);
            }
        });
    }
    let state = adapter.clone();
    window.on_unstage(move |index| {
        let mut adapter = state.borrow_mut();
        if let (Ok(index), Some(window)) = (usize::try_from(index), adapter.window.upgrade()) {
            adapter.action(&window, Action::Unstage(index));
        }
    });
    let state = adapter.clone();
    window.on_toggle_spoiler(move |index| {
        let mut adapter = state.borrow_mut();
        if let (Ok(index), Some(window)) = (usize::try_from(index), adapter.window.upgrade()) {
            adapter.action(&window, Action::ToggleSpoiler(index));
        }
    });
    let state = adapter.clone();
    window.on_aside_unstage(move |index| {
        let mut adapter = state.borrow_mut();
        if let (Ok(index), Some(window)) = (usize::try_from(index), adapter.window.upgrade()) {
            adapter.action(&window, Action::UnstageAside(index));
        }
    });
    let state = adapter.clone();
    window.on_aside_toggle_spoiler(move |index| {
        let mut adapter = state.borrow_mut();
        if let (Ok(index), Some(window)) = (usize::try_from(index), adapter.window.upgrade()) {
            adapter.action(&window, Action::ToggleAsideSpoiler(index));
        }
    });
    let state = adapter.clone();
    window.on_paste_into_composer(move || state.borrow_mut().paste(false));
    let state = adapter.clone();
    window.on_aside_paste(move || state.borrow_mut().paste(true));
    let state = adapter.clone();
    window.on_copy_attachment(move |item, index| {
        let mut adapter = state.borrow_mut();
        if let (Ok(index), Some(window)) = (usize::try_from(index), adapter.window.upgrade()) {
            let item = item.into();
            adapter.action(&window, Action::CopyAttachment { item, index });
        }
    });
    window.on_selection_at(|x, y| {
        i_slint_core::yapfast_selection::copied_at(i_slint_core::lengths::LogicalPoint::new(x, y))
            .unwrap_or_default()
            .into()
    });
    window.on_link_at(|x, y| {
        let point = i_slint_core::lengths::LogicalPoint::new(x, y);
        i_slint_core::yapfast_selection::pressed_link_at(point)
            .as_deref()
            .and_then(web_address)
            .unwrap_or_default()
            .into()
    });
    let state = adapter.clone();
    window.on_attachment_link(move |item, index| {
        let adapter = state.borrow();
        let index_usize = usize::try_from(index).ok();
        if let Some(viewer) = adapter
            .app
            .state
            .viewer
            .as_ref()
            .filter(|v| v.item == item.as_str() && Some(v.index) == index_usize)
            && let Some(standalone) = &viewer.standalone
        {
            return standalone.url.as_str().into();
        }
        let hint = adapter
            .app
            .state
            .viewer
            .as_ref()
            .filter(|v| v.item == item.as_str())
            .map(|v| v.room.as_str());
        index_usize
            .and_then(|index| {
                adapter
                    .app
                    .state
                    .attachment_message(hint, &item)?
                    .1
                    .attachments
                    .get(index)?
                    .url
                    .as_deref()
            })
            .unwrap_or_default()
            .into()
    });
    let state = adapter.clone();
    let weak_window = window.as_weak();
    window.on_save_attachment(move |item, index| {
        let item = item.to_string();
        let index = usize::try_from(index).unwrap_or_default();
        let (name, fallback) = {
            let adapter = state.borrow();
            if let Some(viewer) = adapter
                .app
                .state
                .viewer
                .as_ref()
                .filter(|v| v.item == item.as_str() && v.index == index)
                && let Some(standalone) = viewer.standalone.as_ref()
            {
                (
                    standalone.name.clone(),
                    Some(yapfast_core::application::SaveFallback {
                        room: viewer.room.clone(),
                        url: Some(standalone.url.clone()),
                        standalone: true,
                    }),
                )
            } else {
                let hint = adapter
                    .app
                    .state
                    .viewer
                    .as_ref()
                    .filter(|v| v.item == item.as_str())
                    .map(|v| v.room.as_str());
                if let Some((room, message)) = adapter.app.state.attachment_message(hint, &item)
                    && let Some(attachment) = message.attachments.get(index)
                {
                    (
                        attachment.name.clone(),
                        Some(yapfast_core::application::SaveFallback {
                            room,
                            url: attachment.url.as_deref().map(str::to_owned),
                            standalone: false,
                        }),
                    )
                } else {
                    (String::new(), None)
                }
            }
        };
        let weak = Rc::downgrade(&state);
        let weak_window = weak_window.clone();
        state.borrow_mut().dialog(async move {
            // Only the file name is suggested; a sender cannot choose the
            // folder, hide the file with a leading dot, write to a Windows
            // device name/ADS stream, or reverse how its extension reads.
            let orig_name = name.clone();
            let name = sanitize_attachment_filename(&name);
            let mut dialog = Some(
                rfd::AsyncFileDialog::new()
                    .set_title(super::i18n::tr("Save attachment", "Сохранить вложение"))
                    .set_file_name(name),
            );
            if let Some(window) = weak_window.upgrade() {
                use slint::winit_030::WinitWindowAccessor;
                let _ = window.window().with_winit_window(|winit| {
                    if let Some(d) = dialog.take() {
                        dialog = Some(d.set_parent(winit));
                    }
                });
            }
            let file = dialog.expect("dialog present").save_file().await;
            if let (Some(file), Some(adapter)) = (file, weak.upgrade()) {
                let window = adapter.borrow().window.upgrade();
                if let Some(window) = window {
                    let chosen_name = file
                        .path()
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    let errors = window.global::<AttachmentErrors>();
                    let idx_i32 = i32::try_from(index).unwrap_or(-1);
                    if errors.get_item().as_str() == item && errors.get_index() == idx_i32 {
                        errors.set_item(SharedString::default());
                        errors.set_index(-1);
                        errors.set_message(SharedString::default());
                    }
                    let mut ad = adapter.borrow_mut();
                    if ad.pending_saves.len() >= 16 {
                        ad.pending_saves.pop_front();
                    }
                    ad.pending_saves
                        .push_back((orig_name, chosen_name, item.clone(), idx_i32));
                    ad.action(
                        &window,
                        Action::SaveAttachment {
                            item,
                            index,
                            path: file.path().to_owned(),
                            fallback,
                        },
                    );
                }
            }
        });
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_login(move || {
        if let Some(window) = weak.upgrade() {
            let mut state = state.borrow_mut();
            let busy = state.app.state.busy;
            state.action(
                &window,
                Action::Login {
                    homeserver: window.get_homeserver().into(),
                    username: window.get_username().into(),
                    password: window.get_password().into(),
                },
            );
            if !busy && state.app.state.busy {
                window.set_password(SharedString::default());
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_recover(move || {
        if let Some(window) = weak.upgrade() {
            let mut state = state.borrow_mut();
            let busy = state.app.state.busy;
            state.action(&window, Action::Recover(window.get_recovery().into()));
            if !busy && state.app.state.busy {
                window.set_recovery(SharedString::default());
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_navigate_server(move |id| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .navigate_transition(&window, Navigation::Server(id.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reorder_server(move |source, target, before| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let Adapter { app, layout, .. } = &mut *adapter;
        if refresh::move_rail_server(
            &app.state,
            &mut layout.server_rail_order,
            &mut layout.local_folders,
            &mut layout.open_folders,
            &source,
            &target,
            before,
        ) {
            adapter.layout.write(&adapter.root);
            adapter.sidebar = None;
            adapter.show_sidebar(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_combine_server_folder(move |source, target| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let Adapter { app, layout, .. } = &mut *adapter;
        if refresh::combine_rail_folder(
            &app.state,
            &mut layout.server_rail_order,
            &mut layout.local_folders,
            &mut layout.open_folders,
            &source,
            &target,
        ) {
            adapter.layout.write(&adapter.root);
            adapter.sidebar = None;
            adapter.show_sidebar(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_folder(move |id| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        if !adapter.layout.open_folders.remove(id.as_str()) {
            adapter.layout.open_folders.insert(id.into());
        }
        adapter.layout.write(&adapter.root);
        // What the sidebar was built from leaves the layout out.
        adapter.sidebar = None;
        adapter.show_sidebar(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_aside(move |id| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::OpenAside(id.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_conversation(move |id| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().open_transition(&window, id.into());
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_call(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(&window, Action::GoToCall);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_open_chat(move |id| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::OpenChat(id.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_voice_chat(move |chat| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::ShowVoiceChat(chat));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_room(move |id| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .select_room_transition(&window, id.into());
        }
    });
    for aside in [false, true] {
        let state = adapter.clone();
        let weak = window.as_weak();
        let caret = move |text: SharedString, offset: i32| {
            let Some(window) = weak.upgrade() else { return };
            // Choosing a suggestion moves the cursor while it's being handled.
            let Ok(mut adapter) = state.try_borrow_mut() else {
                return;
            };
            composer_caret(&mut adapter, &window, &text, offset, aside);
        };
        if aside {
            window.on_aside_composer_caret(caret);
        } else {
            window.on_composer_caret(caret);
        }
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_mention_chosen(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let caret = {
            let mut adapter = state.borrow_mut();
            let chosen = usize::try_from(index).ok().and_then(|index| {
                adapter
                    .app
                    .state
                    .mention_suggestions()
                    .into_iter()
                    .nth(index)
            });
            let (Some(chosen), Some(at), Some((sigil, query))) = (
                chosen,
                adapter.mention_at,
                adapter.app.state.mention_query.clone(),
            ) else {
                return;
            };
            let aside = adapter.suggesting_aside;
            let text = adapter.composer_text(aside);
            let end = at + 1 + query.len();
            if text.get(at..end) != Some(format!("{sigil}{query}").as_str()) {
                return;
            }
            let inserted = format!("{}{} ", chosen.sigil(), chosen.name);
            let text = format!("{}{inserted}{}", &text[..at], &text[end..]);
            adapter.mention_at = None;
            adapter.action(&window, Action::MentionQuery(None));
            adapter.set_composer_text(&window, aside, text);
            (aside, at + inserted.len())
        };
        place_composer_caret(&window, caret);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_emoji_suggestion_chosen(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let caret = {
            let mut adapter = state.borrow_mut();
            let chosen = usize::try_from(index)
                .ok()
                .and_then(|index| adapter.models.emoji_suggestions.row_data(index));
            let word = adapter.emoji_word.take();
            adapter.show_emoji_suggestions(&window);
            let (Some(chosen), Some((at, name))) = (chosen, word) else {
                return;
            };
            let aside = adapter.suggesting_aside;
            let text = adapter.composer_text(aside);
            let end = at + 1 + name.len();
            if text.get(at..end) != Some(format!(":{name}").as_str()) {
                return;
            }
            let inserted = format!("{} ", emoji::composer_text(&chosen.key));
            let text = format!("{}{inserted}{}", &text[..at], &text[end..]);
            adapter.set_composer_text(&window, aside, text);
            (aside, at + inserted.len())
        };
        place_composer_caret(&window, caret);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_emoji_suggestion_dismissed(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        adapter.emoji_dismissed = adapter.emoji_word.take().map(|(at, _)| at);
        adapter.show_emoji_suggestions(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_insert_emoji(move |key| {
        let Some(window) = weak.upgrade() else { return };
        let caret = {
            let mut adapter = state.borrow_mut();
            let text = adapter.app.state.draft().to_owned();
            // At the cursor this room's composer last had, else at the end.
            let at = adapter
                .caret
                .as_ref()
                .filter(|(room, _)| adapter.app.state.selected.as_ref() == Some(room))
                .map(|&(_, at)| at)
                .filter(|&at| text.is_char_boundary(at))
                .unwrap_or(text.len());
            let inserted = emoji::composer_text(&key);
            let text = format!("{}{inserted}{}", &text[..at], &text[at..]);
            adapter.action(&window, Action::SetDraft(text));
            at + inserted.len()
        };
        window.invoke_place_composer_caret(i32::try_from(caret).unwrap_or(i32::MAX));
        window.invoke_focus_composer();
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_mention_dismissed(move || {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        adapter.mention_dismissed = adapter.mention_at.take();
        adapter.action(&window, Action::MentionQuery(None));
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_draft_edited(move |text| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        // The caret's move usually took the text already; a second refresh
        // with nothing changed is wasted work on every keystroke.
        if adapter.app.state.draft() != text.as_str() {
            adapter.action(&window, Action::SetDraft(text.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    // The filters only narrow the sidebar's lists.
    window.on_filter_edited(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().show_sidebar(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_category(move |category| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let Navigation::Server(server) = adapter.app.state.navigation.clone() else {
            return;
        };
        let collapsed = adapter.layout.collapsed.entry(server.clone()).or_default();
        if !collapsed.remove(category.as_str()) {
            collapsed.insert(category.into());
        }
        if collapsed.is_empty() {
            adapter.layout.collapsed.remove(&server);
        }
        adapter.layout.write(&adapter.root);
        // What the sidebar was built from leaves the layout out.
        adapter.sidebar = None;
        adapter.show_sidebar(&window);
    });
    // Dragging a Discord server's channels and categories, by their places
    // in its channel list; see RoomList.
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_start_arranging(move |place| {
        let Some(window) = weak.upgrade() else {
            return false;
        };
        let mut adapter = state.borrow_mut();
        let room = usize::try_from(place - 1)
            .ok()
            .and_then(|at| adapter.places.get(at))
            .cloned();
        adapter.arranging = room;
        adapter.show_arranging(&window);
        adapter.arranging.is_some()
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_arrange_room(move |place| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        window.set_room_arranging(0);
        let Some(room) = adapter.arranging.take() else {
            return;
        };
        let landing = adapter
            .places
            .iter()
            .position(|known| *known == room)
            .zip(usize::try_from(place - 1).ok())
            .and_then(|(dragged, onto)| adapter.app.landing(&adapter.places, dragged, onto));
        if let Some(landing) = landing {
            adapter.action(&window, Action::MoveChannel { room, landing });
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_stop_arranging(move || {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().arranging = None;
        window.set_room_arranging(0);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_start_voice_drag(move |source_room, user_id| {
        let Some(window) = weak.upgrade() else {
            return false;
        };
        let adapter = state.borrow();
        let targets = adapter.app.move_targets(&source_room, &user_id);
        if targets.is_empty() {
            window.set_voice_droppable(slint::ModelRc::new(slint::VecModel::from(vec![])));
            return false;
        }
        let target_rooms: std::collections::HashSet<String> =
            targets.into_iter().map(|(r, _)| r).collect();
        let rooms = window.get_rooms();
        let droppable: Vec<bool> = (0..rooms.row_count())
            .map(|i| {
                rooms
                    .row_data(i)
                    .map(|row| target_rooms.contains(row.id.as_str()))
                    .unwrap_or(false)
            })
            .collect();
        window.set_voice_droppable(slint::ModelRc::new(slint::VecModel::from(droppable)));
        true
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_move_voice_participant(move |source_room, user_id, target_room| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        let allowed = adapter
            .app
            .move_targets(&source_room, &user_id)
            .iter()
            .any(|(room, _)| room == target_room.as_str());
        window.set_voice_droppable(slint::ModelRc::new(slint::VecModel::from(vec![])));
        window.set_room_dragging_voice(false);
        if !allowed {
            return;
        }
        let me = adapter.app.state.discord_user.as_deref() == Some(user_id.as_str());
        let action = if me {
            Action::RequestJoinVoice(target_room.to_string())
        } else {
            Action::ChangeMember {
                place: source_room.to_string(),
                user: user_id.to_string(),
                change: yapfast_core::chat::MemberChange::Move(Some(target_room.to_string())),
            }
        };
        adapter.action(&window, action);
    });
    let weak = window.as_weak();
    window.on_stop_voice_drag(move || {
        let Some(window) = weak.upgrade() else { return };
        window.set_voice_droppable(slint::ModelRc::new(slint::VecModel::from(vec![])));
        window.set_room_dragging_voice(false);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_answer_move_sync(move |sync| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::AnswerMoveSync(Some(sync)));
        }
    });
    bind!(on_close_move_sync, Action::AnswerMoveSync(None));
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_friend_filter_edited(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().show_sidebar(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_browse_filter_edited(move || {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().show_sidebar(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_browse_follow(move |room, follow| {
        if let Some(window) = weak.upgrade() {
            let room = room.into();
            state
                .borrow_mut()
                .action(&window, Action::BrowseFollow { room, follow });
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_join_voice(move || {
        if let Some(window) = weak.upgrade() {
            let id = state.borrow().app.state.selected.clone();
            if let Some(id) = id {
                state
                    .borrow_mut()
                    .action(&window, Action::RequestJoinVoice(id));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_mute(move || {
        if let Some(window) = weak.upgrade() {
            if !state.borrow().app.state.voice.active() {
                state.borrow_mut().toggle_on_join(&window, false);
                return;
            }
            let (muted, server_muted, server_deafened) = {
                let adapter = state.borrow();
                let voice = &adapter.app.state.voice;
                let local = voice.participants.iter().find(|person| person.local);
                (
                    voice.muted,
                    local.is_some_and(|person| person.server_muted),
                    local.is_some_and(|person| person.server_deafened),
                )
            };
            if server_deafened {
                let mut adapter = state.borrow_mut();
                adapter.app.state.voice.report_error(Some(
                    super::i18n::tr(
                        "Server Deafened — ask a moderator to undeafen you to hear and speak in this channel.",
                        "Звук отключён сервером — попросите модератора включить вам звук, чтобы слышать и говорить в этом канале.",
                    )
                    .into(),
                ));
                adapter.show_voice(&window);
                return;
            }
            if server_muted {
                let mut adapter = state.borrow_mut();
                adapter.app.state.voice.report_error(Some(
                    super::i18n::tr(
                        "Server Muted — ask a moderator to unmute you to speak in this channel.",
                        "Микрофон отключён сервером — попросите модератора включить ваш микрофон, чтобы говорить в этом канале.",
                    )
                    .into(),
                ));
                adapter.show_voice(&window);
                return;
            }
            let mut adapter = state.borrow_mut();
            let command = voice::Command::Mute(!muted);
            adapter.remember_voice_command(&window, &command);
            adapter.action(&window, Action::Voice(command));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_share(move || {
        if let Some(window) = weak.upgrade() {
            let command = {
                let state = state.borrow();
                let voice = &state.app.state.voice;
                if voice.sharing.is_some() {
                    voice::Command::StopLive
                } else {
                    voice::Command::GoLive(voice.quality)
                }
            };
            state.borrow_mut().action(&window, Action::Voice(command));
        }
    });
    #[cfg(feature = "discord")]
    window.set_share_lists(!yapfast_core::stream_worker::portal_picks());
    #[cfg(feature = "discord")]
    let weak = window.as_weak();
    #[cfg(feature = "discord")]
    window.on_list_share_sources(move || {
        use yapfast_core::stream_worker::{Report, Source, Worker};
        // A picture fills a card in the share menu, in pixels.
        let scale = weak
            .upgrade()
            .map_or(1.0, |window| window.window().scale_factor());
        let (width, height) = ((160.0 * scale).ceil() as u32, (90.0 * scale).ceil() as u32);
        // Listing starts a capturer for screens and one for windows, and
        // looks at each camera, so it runs beside the window, and the menu
        // opens when it's done.
        let weak = weak.clone();
        std::thread::spawn(move || {
            let mut screens = vec![];
            let mut windows = vec![];
            let mut cameras = vec![];
            for listed in yapfast_core::stream_worker::shareable() {
                match listed.source {
                    Source::Display(_) => screens.push(listed),
                    Source::Camera(_) => cameras.push(listed),
                    _ => windows.push(listed),
                }
            }
            let ids: Vec<u64> = screens
                .iter()
                .filter_map(|listed| match listed.source {
                    Source::Display(id) => Some(id),
                    _ => None,
                })
                .collect();
            let opened = weak.upgrade_in_event_loop(move |window| {
                let rows: Vec<ShareScreen> = screens
                    .iter()
                    .map(|listed| ShareScreen {
                        title: listed.title.as_str().into(),
                        picture: Default::default(),
                    })
                    .collect();
                let titles = |listed: &[yapfast_core::stream_worker::Shareable]| {
                    let titles: Vec<SharedString> = listed
                        .iter()
                        .map(|listed| listed.title.as_str().into())
                        .collect();
                    ModelRc::new(VecModel::from(titles))
                };
                window.set_share_screens(Rc::new(VecModel::from(rows)).into());
                window.set_share_windows(titles(&windows));
                window.set_share_cameras(titles(&cameras));
                // Where the system's dialog picks a screen or window, the
                // menu's first choice asks it, before the cameras.
                let dialog = yapfast_core::stream_worker::portal_picks().then_some(Source::Screen);
                SHAREABLE.with_borrow_mut(|shareable| {
                    *shareable = screens
                        .into_iter()
                        .chain(windows)
                        .map(|listed| listed.source)
                        .chain(dialog)
                        .chain(cameras.into_iter().map(|listed| listed.source))
                        .collect();
                });
                window.invoke_show_share_menu();
            });
            if opened.is_err() || ids.is_empty() {
                return;
            }
            // The pictures come from a worker, so capturing the screens takes
            // memory only until they're in.
            let (_worker, mut reports) = match Worker::glance(ids, width, height) {
                Ok(started) => started,
                Err(error) => {
                    tracing::warn!("no pictures of the screens to share: {error:#}");
                    return;
                }
            };
            while let Some(report) = reports.blocking_recv() {
                match report {
                    Report::Screen {
                        id,
                        width,
                        height,
                        rgba,
                    } => {
                        let pixels =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                &rgba, width, height,
                            );
                        let _ = weak.upgrade_in_event_loop(move |window| {
                            let at = SHAREABLE.with_borrow(|shareable| {
                                shareable
                                    .iter()
                                    .position(|source| *source == Source::Display(id))
                            });
                            let screens = window.get_share_screens();
                            if let Some(at) = at
                                && let Some(mut row) = screens.row_data(at)
                            {
                                row.picture = slint::Image::from_rgba8(pixels);
                                screens.set_row_data(at, row);
                            }
                        });
                    }
                    Report::Ended { error } => {
                        if let Some(error) = error {
                            tracing::warn!("no pictures of the screens to share: {error}");
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });
    });
    // Without Discord there's nothing to list; the menu still picks the
    // quality.
    #[cfg(not(feature = "discord"))]
    let weak = window.as_weak();
    #[cfg(not(feature = "discord"))]
    window.on_list_share_sources(move || {
        if let Some(window) = weak.upgrade() {
            window.invoke_show_share_menu();
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_go_live(move |source, resolution, fps, high_quality| {
        if let Some(window) = weak.upgrade() {
            #[cfg(feature = "discord")]
            {
                let picked =
                    SHAREABLE.with_borrow(|shareable| shareable.get(source as usize).cloned());
                yapfast_core::stream_worker::pick(
                    picked.unwrap_or(yapfast_core::stream_worker::Source::Screen),
                );
            }
            #[cfg(not(feature = "discord"))]
            let _ = source;
            let resolution = match resolution {
                0 => voice::Resolution::P720,
                2 => voice::Resolution::Source,
                _ => voice::Resolution::P1080,
            };
            let quality = voice::StreamQuality {
                resolution,
                fps: fps.clamp(1, 60) as u32,
                high_quality,
            };
            state
                .borrow_mut()
                .action(&window, Action::Voice(voice::Command::GoLive(quality)));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_switch_live(move |source| {
        if let Some(window) = weak.upgrade() {
            #[cfg(feature = "discord")]
            if let Some(picked) =
                SHAREABLE.with_borrow(|shareable| shareable.get(source as usize).cloned())
            {
                yapfast_core::stream_worker::pick(picked);
            }
            #[cfg(not(feature = "discord"))]
            let _ = source;
            state
                .borrow_mut()
                .action(&window, Action::Voice(voice::Command::SwitchLive));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_voice_person(move |room, user| {
        if let Some(window) = weak.upgrade() {
            state.borrow_mut().action(
                &window,
                Action::ShowVoicePerson {
                    room: room.into(),
                    user: user.into(),
                },
            );
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_watch_stream(move |id| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            let new_user = id.to_string();
            if window.get_dm_call_mode() {
                window.set_voice_grid_mode(false);
            }
            // Clear watch_frame so stale frames from the previous stream do not linger
            window.set_watch_frame(slint::Image::default());
            // If replacing, clear the replaced stream's frame from stream_frames
            if let Some(super::tiles::Focus::Stream(old_user)) = &adapter.call_focus
                && old_user != &new_user
                && let Some(old_pos) = adapter
                    .app
                    .state
                    .voice
                    .participants
                    .iter()
                    .position(|p| &p.id == old_user)
                && old_pos < adapter.models.stream_frames.row_count()
            {
                adapter
                    .models
                    .stream_frames
                    .set_row_data(old_pos, slint::Image::default());
                if let Some(mut row) = adapter.models.participants.row_data(old_pos) {
                    row.stream_ready = false;
                    row.watched = false;
                    adapter.models.participants.set_row_data(old_pos, row);
                }
            }
            adapter.call_focus = Some(super::tiles::Focus::Stream(new_user.clone()));
            window.set_watch_user(new_user.into());
            adapter.action(&window, Action::Voice(voice::Command::Watch(id.into())));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_add_stream(move |id| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            add_stream(&mut adapter, &window, id.as_str());
        }
    });
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_replace_watched_stream(move |old_id| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut adapter = state.borrow_mut();
            if !window.get_stream_limit_open() {
                return;
            }
            window.set_stream_limit_open(false);
            let Some(mut request) = adapter.pending_stream_limit_target.take() else {
                return;
            };
            request.replace = Some(old_id.to_string());
            let user = request.user.clone();
            let effects = adapter
                .app
                .dispatch(Action::Voice(voice::Command::AddStream(request)));
            if !effects.iter().any(|e| {
                matches!(
                    e,
                    Effect::Backend(yapfast_core::chat::Command::Voice(
                        voice::Command::AddStream(_)
                    ))
                )
            }) {
                adapter.show_local_notice(
                    &window,
                    super::i18n::tr(
                        "Could not replace stream — the call or stream changed.",
                        "Не удалось заменить стрим — звонок или стрим изменился.",
                    )
                    .to_owned(),
                    4,
                );
                return;
            }
            adapter.execute(effects);
            adapter.call_focus = Some(super::tiles::Focus::Stream(user));
            adapter.show_stage(&window);
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_stop_watching(move |id| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            let target_user = if id.is_empty() {
                match &adapter.call_focus {
                    Some(super::tiles::Focus::OwnScreen) => return,
                    Some(super::tiles::Focus::Stream(u))
                        if adapter
                            .app
                            .state
                            .voice
                            .watching
                            .iter()
                            .any(|w| &w.user == u) =>
                    {
                        Some(u.clone())
                    }
                    _ => adapter
                        .app
                        .state
                        .voice
                        .watching
                        .first()
                        .map(|w| w.user.clone()),
                }
            } else {
                Some(id.to_string())
            };

            if let Some(ref target) = target_user {
                // 1. Immediately clear the stopped stream's frame from stream_frames
                if let Some(pos) = adapter
                    .app
                    .state
                    .voice
                    .participants
                    .iter()
                    .position(|p| &p.id == target)
                    && pos < adapter.models.stream_frames.row_count()
                {
                    adapter
                        .models
                        .stream_frames
                        .set_row_data(pos, slint::Image::default());
                    if let Some(mut row) = adapter.models.participants.row_data(pos) {
                        row.stream_ready = false;
                        row.watched = false;
                        adapter.models.participants.set_row_data(pos, row);
                    }
                }
                // 2. If the stopped stream was the focused stream, switch focus to another remaining watched stream
                if matches!(&adapter.call_focus, Some(super::tiles::Focus::Stream(u)) if u == target) {
                    let next_focus = adapter
                        .app
                        .state
                        .voice
                        .watching
                        .iter()
                        .find(|w| &w.user != target)
                        .map(|w| super::tiles::Focus::Stream(w.user.clone()));
                    adapter.call_focus = next_focus;
                    window.set_watch_frame(slint::Image::default());
                }
                // 3. Synchronously remove from watching so video tick immediately discards any late frames
                adapter
                    .app
                    .state
                    .voice
                    .watching
                    .retain(|w| &w.user != target);
            }

            // 4. Dispatch stop command to backend
            adapter.action(
                &window,
                Action::Voice(voice::Command::StopWatching(target_user)),
            );

            // 5. Immediately refresh UI stage and participants synchronously
            adapter.show_stage(&window);
            adapter.show_voice(&window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_set_layout_mode(move |focus_mode| {
        if let Some(window) = weak.upgrade() {
            if window.get_dm_call_mode() {
                let slot = if focus_mode {
                    window.get_single_watched_slot().max(0)
                } else {
                    -1
                };
                window.invoke_focus_tile(slot);
            } else {
                let mut adapter = state.borrow_mut();
                if focus_mode && adapter.call_focus.is_none() {
                    adapter.call_focus = adapter
                        .app
                        .state
                        .voice
                        .watching
                        .first()
                        .map(|w| super::tiles::Focus::Stream(w.user.clone()));
                }
                adapter.show_stage(&window);
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_inspect_stream(move |id| {
        if let Some(window) = weak.upgrade() {
            window.set_inspector_id(id);
            state.borrow().sync_inspector(&window);
        }
    });
    // Frames skip the application state, which would redraw far more than the pictures.
    let state = adapter.clone();
    let weak = window.as_weak();
    let mut rgba_scratch = Vec::new();
    #[cfg(test)]
    let mut share_pool = FramePool::new();
    let mut watch_pools: std::collections::HashMap<_, FramePool> = std::collections::HashMap::new();
    let mut video_pool = FramePool::new();
    let stream_wake = make_stream_wake(&weak, &Arc::new(std::sync::atomic::AtomicBool::new(false)));
    adapter.borrow_mut().stream_wake = Some(stream_wake.clone());
    adapter
        .borrow()
        .converters
        .borrow()
        .route(stream_wake.clone());
    let mut last_video_placement: Option<VideoPlacementKey> = None;
    window.on_stream_tick(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let Ok(adapter) = state.try_borrow() else {
            // Re-schedule after the current RefCell borrow finishes so camera
            // placement and frames are never dropped during show_voice/visibility updates.
            stream_wake();
            return;
        };
        if adapter.window.upgrade().is_none(){return;}
        let mut converters=adapter.converters.borrow_mut();
        #[cfg(test)]
        let sync_watches=!converters.test_event_loop;
        #[cfg(not(test))]
        let sync_watches=false;
        let Converters{share:share_converter,watch:watch_converters,..}=&mut *converters;
        #[cfg(test)] let _=share_converter;
        let voice = &adapter.app.state.voice;
        let surface_hidden = window.get_stream_surface_hidden()
            || window.window().is_minimized()
            || super::SURFACE_PAUSED.get();
        let grid_shown = !surface_hidden && window.get_grid_shown();
        let pip_shown = !surface_hidden && window.get_pip_shown();
        let pip_kind = window.get_pip_kind();
        let voice_grid_mode = window.get_voice_grid_mode();
        let compact_call = window.get_compact_call();
        let streams_visible = grid_shown || pip_shown;
        let popout_target = adapter.popout.active_target();
        if surface_hidden && popout_target.is_none() && adapter.visibility.is_low_memory() {
            if !watch_pools.is_empty() {
                watch_pools.clear();
                watch_pools.shrink_to_fit();
            }
            video_pool = FramePool::new();
            if rgba_scratch.capacity() > 0 {
                rgba_scratch = Vec::new();
            }
        }
        let share_popped = popout_target == Some("__local__");
        let force_refresh =
            (streams_visible || popout_target.is_some()) && adapter.stream_refresh_needed.replace(false);
        let stream_count = voice.watching.len() + usize::from(voice.sharing.is_some());
        let mut any_scaled_target = false;
        let primary_watching = voice.watching.first().map(|w| w.user.as_str());
        let is_dm_call = voice
            .room
            .as_deref()
            .and_then(|id| adapter.app.state.rooms.iter().find(|r| r.id == id))
            .is_some_and(|r| r.direct && r.capabilities.dm_calls);
        let stage = super::tiles::Stage {
            participants: &voice.participants,
            sharing: voice.sharing.is_some(),
            watching: &voice.watching,
            include_unwatched_streams: is_dm_call,
        };
        let large_focus = stage.large_focus(adapter.call_focus.as_ref(), primary_watching);
        let share_is_large = matches!(large_focus, Some(super::tiles::Focus::OwnScreen));
        let watch_user=window.get_watch_user();
        let active_watch_user=(!watch_user.is_empty()).then_some(watch_user.as_str());
        let visible_slot=|slot:usize| adapter.tiles.is_none_or(|tiles|tiles.shown_at(slot,1.0).is_some());
        let dm_focus=dm_large_slot(&window);
        let main_target=|slot:usize,large:bool,pip:bool| {
            if !grid_shown {return (pip_shown && pip).then_some(Some(PIP_BOUNDS));}
            if is_dm_call {
                if let Some(active)=dm_focus {return (slot==active).then_some(None);}
                return visible_slot(slot).then_some(None);
            }
            if compact_call {Some(Some(STRIP_BOUNDS))}
            else if voice_grid_mode && stream_count>=2 {Some((slot>=usize::from(stage.sharing)).then_some(MULTI_GRID_BOUNDS))}
            else if large {Some(None)}
            else if window.get_stage_full_active() {None}
            else {Some(Some(STRIP_BOUNDS))}
        };
        let main_share=stage.sharing.then(||main_target(0,share_is_large,pip_kind==2)).flatten();
        let share_target=if share_popped {Some(None)}else{main_share};
        if main_share.is_none() && window.get_share_frame().size().width>0{window.set_share_frame(Default::default());}
        if let Some(sharing) = voice.sharing.as_ref() {
            let throttled =
                cfg!(windows) && !super::FOCUSED.get() && !adapter.layout.enhanced_live_preview && !share_popped;
            sharing.frames.set_preview_demand(
                share_target.is_some() && (window.window().is_visible() || share_popped),
                throttled,
            );
        }
        if let Some(target) = share_target {
            if target.is_some() {
                any_scaled_target = true;
            }
            if let Some(sharing) = voice.sharing.as_ref() {
                #[cfg(not(test))]
                let frame = {
                    let converter = match share_converter.as_mut() {
                        Some(existing) if existing.same_frames(&sharing.frames) => {
                            existing.update_target(target, force_refresh);
                            existing
                        }
                        existing => {
                            if existing.is_some() && window.get_share_frame().size().width > 0 {
                                window.set_share_frame(slint::Image::default());
                            }
                            share_converter.insert(AsyncStreamConverter::start(
                                sharing.frames.clone(),
                                target,
                                stream_wake.clone(),
                            ))
                        }
                    };
                    converter.take_ready()
                };
                #[cfg(test)]
                let frame = fill_stream_frame(
                    &sharing.frames,
                    &mut share_pool,
                    target,
                    &mut rgba_scratch,
                    force_refresh || window.get_share_frame().size().width == 0,
                )
                .map(|(img, _)| img);
                if let Some(frame) = frame {
                    if share_popped {
                        adapter.popout.push_frame(
                            "__local__",
                            frame.clone(),
                            &window.get_share_status(),
                            "",
                        );
                    }
                    if main_share.is_some() {
                        window.set_share_frame(frame);
                    }
                }
            }
        } else if voice.sharing.is_none() || surface_hidden {
            #[cfg(not(test))]
            {
                *share_converter = None;
            }
            #[cfg(test)]
            if !share_pool.is_empty() {
                share_pool.clear();
            }
            if window.get_share_frame().size().width > 0 {
                window.set_share_frame(slint::Image::default());
            }
        } else {
            // Window is alive and sharing continues (e.g. user clicked a text channel
            // or PiP shows another stream): pause the converter instead of tearing it down
            // so returning to the stage resumes without spawning threads or flashing black.
            #[cfg(not(test))]
            if let Some(converter) = share_converter.as_ref() {
                converter.set_paused(true);
            }
        }
        let placement_key = video_placement_key(&adapter, &window, grid_shown, pip_shown);
        if force_refresh || placement_key != last_video_placement {
            if placement_key.is_some() {
                place_videos(&adapter, &window, grid_shown, pip_shown);
                last_video_placement = video_placement_key(&adapter, &window, grid_shown, pip_shown);
            } else {
                last_video_placement = None;
            }
        }
        if !surface_hidden {
            let frames = &adapter.models.participant_frames;
            for (index, person) in voice.participants.iter().enumerate() {
                if let Some(feed) = &person.video
                    && feed.shown_at().is_some()
                    && index < frames.row_count()
                    && let Some(frame) = feed.take(pictures::frame).or_else(|| {
                        let empty = frames
                            .row_data(index)
                            .is_none_or(|image| image.size().width == 0);
                        if force_refresh || empty {
                            feed.show_latest(pictures::frame)
                        } else {
                            None
                        }
                    })
                {
                    frames.set_row_data(index, frame);
                }
            }
            if let Some(frame) = adapter.camera_test.as_ref().and_then(|(_, feed)| {
                feed.take(pictures::frame).or_else(|| {
                    if window.get_camera_preview().size().width == 0 {
                        feed.show_latest(pictures::frame)
                    } else {
                        None
                    }
                })
            }) {
                window.set_camera_preview(frame);
            }
        } else {
            // Clear latched wake flags so returning from hidden/minimized visibility
            // never deadlocks subsequent camera frames.
            for person in &voice.participants {
                if let Some(feed) = &person.video {
                    feed.clear_wake();
                }
            }
            if let Some((_, feed)) = adapter.camera_test.as_ref() {
                feed.clear_wake();
            }
        }
        if !watch_pools.is_empty() {
            watch_pools.retain(|user, _| voice.watching.iter().any(|w| &w.user == user));
        }
        if !watch_converters.is_empty() {
            watch_converters.retain(|user, _| voice.watching.iter().any(|w| &w.user == user));
        }
        let stream_frames = &adapter.models.stream_frames;
        let mut watch_frame_visible = false;
        for (index, person) in voice.participants.iter().enumerate() {
            if let Some(watching) = voice.watching.iter().find(|w| w.user == person.id) {
                let is_large_watch =
                    matches!(&large_focus, Some(super::tiles::Focus::Stream(u)) if u == &person.id);
                let is_watch_frame_user = active_watch_user == Some(person.id.as_str());
                let is_popped_watch = popout_target == Some(person.id.as_str());
                let main_watch=stage.streams().position(|person|person==index).and_then(|pos|main_target(pos+usize::from(stage.sharing),is_large_watch,pip_kind==1 && is_watch_frame_user));
                let watch_target=if is_popped_watch {Some(None)} else {main_watch};
                if watching.frames.is_none() && watch_converters.remove(&person.id).is_some() {
                    if index < stream_frames.row_count(){stream_frames.set_row_data(index,Default::default());}
                    if is_watch_frame_user {window.set_watch_frame(Default::default());}
                }
                if is_watch_frame_user && main_watch.is_some() {watch_frame_visible=true;}
                if (!grid_shown || main_watch.is_none()) && index<stream_frames.row_count() && stream_frames.row_data(index).is_some_and(|image| image.size().width>0) {
                    stream_frames.set_row_data(index,Default::default());
                }
                if let Some(target) = watch_target {
                    if target.is_some() {
                        any_scaled_target = true;
                    }
                    if let Some(frames) = watching.frames.as_ref() {
                        frames.set_watch_visible(true);
                        let can_store = main_watch.is_some() && index < stream_frames.row_count();
                        let frame = if !sync_watches {
                            let missing_watch = is_watch_frame_user && main_watch.is_some() && window.get_watch_frame().size().width == 0;
                            let needs_grid_repopulate = can_store
                                && grid_shown
                                && stream_frames
                                    .row_data(index)
                                    .is_none_or(|img| img.size().width == 0);
                            let existing = watch_converters.get(&person.id);
                            let replaced_source = existing.is_some_and(|c| !c.same_frames(frames));
                            if existing.is_none() || replaced_source {
                                // Keep the last clean frame visible across transient source replacement
                                // instead of blanking to a 0x0 black rectangle before the next IDR arrives.
                                watch_converters.insert(
                                    person.id.clone(),
                                    AsyncStreamConverter::start(
                                        frames.clone(),
                                        target,
                                        stream_wake.clone(),
                                    ),
                                );
                            } else if let Some(converter) = watch_converters.get_mut(&person.id) {
                                // A row may have been cleared during hand-off even if the
                                // bounds did not change (notably when a popout stayed open).
                                let empty=needs_grid_repopulate || missing_watch;
                                let refill=empty && !converter.refill_pending;
                                converter.refill_pending=empty;
                                converter.update_target(target, force_refresh || refill);
                            }
                            if can_store || is_watch_frame_user || is_popped_watch {
                                if let Some(converter) = watch_converters.get_mut(&person.id) {
                                    if converter.is_alive() {
                                        let ready=converter.take_ready();
                                        if ready.is_some(){converter.refill_pending=false;}
                                        ready
                                    } else {
                                        // Bounded fallback when converter thread failed to spawn:
                                        // avoid silent stall or infinite thread respawn loop.
                                        let pool =
                                            watch_pools.entry(person.id.clone()).or_default();
                                        fill_stream_frame(
                                            frames,
                                            pool,
                                            target,
                                            &mut rgba_scratch,
                                            force_refresh || needs_grid_repopulate || missing_watch,
                                        )
                                        .map(|(img, _)| img)
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else if can_store || is_watch_frame_user || is_popped_watch {
                            let needs_current = force_refresh
                                || (is_watch_frame_user && window.get_watch_frame().size().width == 0)
                                || (can_store && stream_frames.row_data(index).is_none_or(|img| img.size().width == 0));
                            let pool = watch_pools.entry(person.id.clone()).or_default();
                            fill_stream_frame(frames,pool,target,&mut rgba_scratch,needs_current).map(|(img,_)|img)
                        } else {None};
                        if let Some(frame) = frame {
                            let is_first_frame = can_store
                                && stream_frames
                                    .row_data(index)
                                    .is_none_or(|img| img.size().width == 0);
                            if is_popped_watch {
                                let (status, stats) = if can_store {
                                    adapter
                                        .models
                                        .participants
                                        .row_data(index)
                                        .map(|r| {
                                            (r.stream_status.to_string(), r.stream_stats.to_string())
                                        })
                                        .unwrap_or_default()
                                } else {
                                    (String::new(), String::new())
                                };
                                let status = if !status.is_empty() {
                                    status
                                } else if is_watch_frame_user {
                                    window.get_watch_status().to_string()
                                } else {
                                    String::new()
                                };
                                adapter.popout.push_frame(
                                    &person.id,
                                    frame.clone(),
                                    &status,
                                    &stats,
                                );
                            }
                            // Layout preference is not the effective layout: Grid falls back to
                            // Focus with one source. Both bindings must share the very same image.
                            let write_watch_frame = main_watch.is_some() && is_watch_frame_user;
                            let write_stream_row = can_store && grid_shown;
                            if write_stream_row {
                                stream_frames.set_row_data(index, frame.clone());
                            } else if can_store
                                && !grid_shown
                                && stream_frames
                                    .row_data(index)
                                    .is_some_and(|img| img.size().width > 0)
                            {
                                // Release stale full-resolution grid buffer while viewing PiP/popout.
                                stream_frames.set_row_data(index, slint::Image::default());
                            }
                            if write_watch_frame {
                                window.set_watch_frame(frame);
                            }
                            if tracing::enabled!(target: "yapfast_stream", tracing::Level::INFO) {
                                thread_local! {
                                    static LAST_STREAM_FRAME_LOG: std::cell::Cell<Option<std::time::Instant>> =
                                        const { std::cell::Cell::new(None) };
                                }
                                LAST_STREAM_FRAME_LOG.with(|last| {
                                    let now = std::time::Instant::now();
                                    if is_first_frame
                                        || last
                                            .get()
                                            .is_none_or(|at| now - at >= std::time::Duration::from_secs(5))
                                    {
                                        last.set(Some(now));
                                        tracing::info!(target: "yapfast_stream", first = is_first_frame,
                                            focused = is_large_watch, "stream frame published to UI");
                                    }
                                });
                            }
                            adapter
                                .live_watched_streams
                                .borrow_mut()
                                .insert(person.id.clone());
                            if can_store
                                && let Some(mut row) = adapter.models.participants.row_data(index)
                                && !row.stream_ready
                            {
                                row.stream_ready = true;
                                adapter.models.participants.set_row_data(index, row);
                            }
                        }
                    }
                } else if surface_hidden {
                    if let Some(frames) = watching.frames.as_ref() {
                        frames.set_watch_visible(false);
                    }
                    watch_converters.remove(&person.id);
                    if let Some(pool) = watch_pools.get_mut(&person.id) {
                        pool.clear();
                    }
                    if index < stream_frames.row_count()
                        && stream_frames
                            .row_data(index)
                            .is_some_and(|img| img.size().width > 0)
                    {
                        stream_frames.set_row_data(index, slint::Image::default());
                    }
                } else {
                    if let Some(frames) = watching.frames.as_ref() {
                        frames.set_watch_visible(false);
                    }
                    // Transiently hidden (e.g. switched to text chat or another stream in PiP):
                    // pause converter; once its 2s reclaim grace elapses, also drop stale UI row image.
                    if let Some(converter) = watch_converters.get(&person.id) {
                        converter.set_paused(true);
                        if converter.has_reclaimed_for_pause()
                            && index < stream_frames.row_count()
                            && stream_frames
                                .row_data(index)
                                .is_some_and(|img| img.size().width > 0)
                        {
                            stream_frames.set_row_data(index, slint::Image::default());
                        }
                    }
                }
            }
        }
        if !watch_frame_visible && window.get_watch_frame().size().width > 0 {
            window.set_watch_frame(slint::Image::default());
        }
        let video = adapter.app.state.video.as_ref();
        if video.is_none() && !video_pool.is_empty() {
            video_pool.clear();
        }
        let taken = video.and_then(|video| {
            let frame = video.frames.as_ref()?.take_timed(|w, h, pixels| {
                video_pool
                    .fill(w, h, pixels, None, None, &mut rgba_scratch)
                    .0
            })?;
            Some((video, frame))
        });
        if taken.is_none() && video.is_some_and(|video| !video.playing && !video.loading) {
            // Half a second without a picture: a paused video's ticks stop.
            let now = std::time::Instant::now();
            let since = adapter.video_quiet_since.get().unwrap_or(now);
            adapter.video_quiet_since.set(Some(since));
            if now.saturating_duration_since(since) >= Duration::from_millis(500) {
                window.set_video_active(false);
            }
        }
        if let Some((video, (frame, time))) = taken {
            adapter.video_quiet_since.set(None);
            let player = window.global::<VideoPlayer>();
            if video.size != Some((0, 0)) {
                player.set_frame(frame);
                player.set_has_frame(true);
            }
            // The last picture shows a little before the end.
            let time = match video.duration_ms {
                Some(duration) if video.ended => duration,
                _ => time,
            };
            if let Some(duration) = video.duration_ms.filter(|duration| *duration > 0) {
                player.set_progress((time as f64 / duration as f64).min(1.0) as f32);
            }
            player.set_time(refresh::video_time(time, video.duration_ms).into());
        }
        if !any_scaled_target && rgba_scratch.capacity() > 0 {
            rgba_scratch = Vec::new();
        }
    });
    // The video playing: started from its cell, controlled from its bar.
    let player = window.global::<VideoPlayer>();
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_stop(move || {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::Video(VideoCommand::Stop));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_play(move |item, index, width, height| {
        if let Some(window) = weak.upgrade() {
            let scale = window.window().scale_factor();
            let pixels = |side: f32| (side * scale).round().max(1.0) as u32;
            let (width, height) = (pixels(width), pixels(height));
            let action = Action::PlayVideo {
                item: item.into(),
                index: index as usize,
                width,
                height,
            };
            let mut adapter = state.borrow_mut();
            adapter.video_cell.set((width, height));
            adapter.action(&window, action);
        }
    });
    // Full screen, its pictures come at the viewer's size; back in its
    // cell, at the cell's.
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_expand(move |expanded| {
        if let Some(window) = weak.upgrade() {
            window.global::<VideoPlayer>().set_expanded(expanded);
            if !expanded {
                let mut adapter = state.borrow_mut();
                let (width, height) = adapter.video_cell.get();
                adapter.action(&window, Action::Video(VideoCommand::Size { width, height }));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_resize(move |width, height| {
        if let Some(window) = weak.upgrade()
            && window.global::<VideoPlayer>().get_expanded()
        {
            let scale = window.window().scale_factor();
            let pixels = |side: f32| (side * scale).round().max(1.0) as u32;
            let size = VideoCommand::Size {
                width: pixels(width),
                height: pixels(height),
            };
            state.borrow_mut().action(&window, Action::Video(size));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_toggle(move || {
        if let Some(window) = weak.upgrade() {
            let playing = state
                .borrow()
                .app
                .state
                .video
                .as_ref()
                .is_some_and(|video| video.playing);
            let command = if playing {
                VideoCommand::Pause
            } else {
                VideoCommand::Play
            };
            state.borrow_mut().action(&window, Action::Video(command));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_seek(move |fraction| {
        if let Some(window) = weak.upgrade() {
            let duration = state
                .borrow()
                .app
                .state
                .video
                .as_ref()
                .and_then(|video| video.duration_ms);
            if let Some(duration) = duration {
                let at = (f64::from(fraction.clamp(0.0, 1.0)) * duration as f64) as u64;
                state
                    .borrow_mut()
                    .action(&window, Action::Video(VideoCommand::Seek(at)));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_mute(move |muted| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::Video(VideoCommand::Mute(muted)));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    player.on_change_volume(move |volume| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::Video(VideoCommand::Volume(volume)));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_join_unmuted(move || {
        if let Some(window) = weak.upgrade() {
            if let Ok(mut ad) = state.try_borrow_mut() {
                ad.apply_join_unmuted(&window);
            } else {
                let (state, weak) = (Rc::downgrade(&state), weak.clone());
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let (Some(state), Some(window)) = (state.upgrade(), weak.upgrade()) {
                        state.borrow_mut().apply_join_unmuted(&window);
                    }
                });
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_join_deafened(move || {
        if let Some(window) = weak.upgrade() {
            if let Ok(mut ad) = state.try_borrow_mut() {
                ad.apply_join_deafened(&window);
            } else {
                let (state, weak) = (Rc::downgrade(&state), weak.clone());
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let (Some(state), Some(window)) = (state.upgrade(), weak.upgrade()) {
                        state.borrow_mut().apply_join_deafened(&window);
                    }
                });
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_fake_deafen(move || {
        if let Some(window) = weak.upgrade() {
            if !window.get_fake_deafen_plugin() {
                return;
            }
            state.borrow_mut().action(&window, Action::ToggleFakeDeafen);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_deafen(move || {
        if let Some(window) = weak.upgrade() {
            if !state.borrow().app.state.voice.active() {
                state.borrow_mut().toggle_on_join(&window, true);
                return;
            }
            let (deafened, server_deafened) = {
                let adapter = state.borrow();
                let voice = &adapter.app.state.voice;
                let local = voice.participants.iter().find(|person| person.local);
                (
                    voice.deafened,
                    local.is_some_and(|person| person.server_deafened),
                )
            };
            if server_deafened {
                let mut adapter = state.borrow_mut();
                adapter.app.state.voice.report_error(Some(
                    super::i18n::tr(
                        "Server Deafened — ask a moderator to undeafen you to hear and speak in this channel.",
                        "Звук отключён сервером — попросите модератора включить вам звук, чтобы слышать и говорить в этом канале.",
                    )
                    .into(),
                ));
                adapter.show_voice(&window);
                return;
            }
            let mut adapter = state.borrow_mut();
            let command = voice::Command::Deafen(!deafened);
            adapter.remember_voice_command(&window, &command);
            adapter.action(&window, Action::Voice(command));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_search_settings(move |query| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let with_discord = window.get_discord_build();
        let hits =
            super::settings_search::search(query.as_str(), with_discord, super::i18n::is_ru());
        state.borrow().models.settings_search_hits.set_vec(hits);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_jump_setting(move |section, key| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let key_str = key.as_str();
        if section == 7 {
            state.borrow_mut().ensure_appearance_synced(&window);
            match key_str {
                "appearance.import-share" => {
                    if window.get_theme_editor() {
                        window.invoke_cancel_theme();
                    }
                    window.set_appearance_tab(2);
                }
                "appearance.compact-density" | "appearance.show-dividers" => {
                    if !window.get_theme_editor() {
                        window.invoke_new_theme();
                    }
                }
                _ => {
                    if window.get_theme_editor() {
                        window.invoke_cancel_theme();
                    }
                    window.set_appearance_tab(0);
                }
            }
        } else if section == 9 {
            if key_str == "plugins.high-fps" {
                if window.global::<Looks>().get_better_animations() {
                    window.global::<AnimConfig>().set_settings_expanded(true);
                } else {
                    window
                        .global::<SettingsJump>()
                        .set_active_key("plugins.better-animations".into());
                }
            } else if key_str.starts_with("plugins.role-colors-") {
                if window.get_role_colors_everywhere() {
                    window
                        .global::<RoleColorConfig>()
                        .set_settings_expanded(true);
                } else {
                    window
                        .global::<SettingsJump>()
                        .set_active_key("plugins.role-colors".into());
                }
            } else if key_str == "plugins.message-translator-language"
                && !window.get_translator_plugin()
            {
                window
                    .global::<SettingsJump>()
                    .set_active_key("plugins.message-translator".into());
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_translate_language_chosen(move |index| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let code =
            yapfast_core::translate::target_language_code(usize::try_from(index).unwrap_or(0));
        let mut adapter = state.borrow_mut();
        adapter.layout.translate_target_lang = Some(code.to_owned());
        adapter.layout.write(&adapter.root);
        adapter.action(&window, Action::SetTranslateTargetLang(code.to_owned()));
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_translate_message(move |item| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::TranslateMessage(item.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_hide_translation(move |item| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::HideTranslation(item.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_export_chat(move |room| {
        if let Some(window) = weak.upgrade() {
            state
                .borrow_mut()
                .action(&window, Action::ExportChat(room.into()));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_microphone(move |index| {
        if let Some(window) = weak.upgrade() {
            let id = usize::try_from(index).ok().and_then(|index| {
                state
                    .borrow()
                    .app
                    .state
                    .voice
                    .microphones
                    .get(index)
                    .map(|device| device.id.clone())
            });
            if let Some(id) = id {
                let mut adapter = state.borrow_mut();
                if adapter.meter.is_some() {
                    adapter.meter = Some(InputMeter::start(Some(&id)));
                }
                #[cfg(feature = "discord")]
                if adapter.gate_meter.is_some() {
                    adapter.gate_meter = None;
                    adapter.gate_meter =
                        Some(yapfast_core::discord_audio::GateMeter::start(Some(&id)));
                }
                #[cfg(feature = "discord")]
                if adapter.mic_test.is_some() {
                    let speaker = adapter.app.state.voice.speaker.clone();
                    adapter.mic_test = None;
                    adapter.mic_test = Some(yapfast_core::discord_audio::MicTest::start(
                        Some(&id),
                        speaker.as_deref(),
                    ));
                }
                adapter.action(&window, Action::Voice(voice::Command::Microphone(id)));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_speaker(move |index| {
        if let Some(window) = weak.upgrade() {
            let id = usize::try_from(index).ok().and_then(|index| {
                state
                    .borrow()
                    .app
                    .state
                    .voice
                    .speakers
                    .get(index)
                    .map(|device| device.id.clone())
            });
            if let Some(id) = id {
                let mut adapter = state.borrow_mut();
                #[cfg(feature = "discord")]
                if adapter.mic_test.is_some() {
                    let mic = adapter.app.state.voice.microphone.clone();
                    adapter.mic_test = None;
                    adapter.mic_test = Some(yapfast_core::discord_audio::MicTest::start(
                        mic.as_deref(),
                        Some(&id),
                    ));
                }
                adapter.action(&window, Action::Voice(voice::Command::Speaker(id)));
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_play_soundboard(move |id| {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().action(
            &window,
            Action::Voice(voice::Command::Soundboard(id.into())),
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_preview_soundboard(move |id| {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().action(
            &window,
            Action::Voice(voice::Command::PreviewSound(id.into())),
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_favorite_soundboard(move |id, favorite| {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().action(
            &window,
            Action::Voice(voice::Command::FavoriteSound(id.into(), favorite)),
        );
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_soundboard_volume_committed(move |volume| {
        let Some(window) = weak.upgrade() else { return };
        state
            .borrow_mut()
            .action(&window, Action::SoundboardVolume(volume as f32));
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_entrance_sounds_wanted(move || {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().action(&window, Action::LoadSoundCatalog);
    });
    // Another server's entrance sound shows.
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_entrance_server_chosen(move |_| {
        let Some(window) = weak.upgrade() else { return };
        state.borrow_mut().refresh(&window);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_choose_entrance_sound(move |id| {
        let Some(window) = weak.upgrade() else { return };
        let server = {
            let adapter = state.borrow();
            usize::try_from(window.get_entrance_server())
                .ok()
                .and_then(|index| adapter.entrance_servers.get(index).cloned())
                .flatten()
        };
        let sound = (!id.is_empty()).then(|| id.to_string());
        state
            .borrow_mut()
            .action(&window, Action::SetJoinSound { server, sound });
    });
    // The sounds' custom emoji come once the soundboard shows.
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_soundboard_opened(move || {
        let Some(window) = weak.upgrade() else { return };
        let pictures: Vec<String> = state
            .borrow()
            .app
            .state
            .voice
            .soundboard
            .iter()
            .flat_map(|groups| groups.iter())
            .flat_map(|group| &group.sounds)
            .filter_map(|sound| sound.picture.clone())
            .collect();
        if !pictures.is_empty() {
            state
                .borrow_mut()
                .action(&window, Action::LoadPictures(pictures));
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_camera(move || {
        let Some(window) = weak.upgrade() else { return };
        // A click while the camera starts cancels it.
        let on = state.borrow().app.state.voice.camera_phase == voice::CameraPhase::Off;
        state
            .borrow_mut()
            .action(&window, Action::Voice(voice::Command::Video(on)));
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    let pending_tiles = Rc::new(Cell::new(None));
    window.on_call_tiles(
        move |columns,
              width,
              height,
              gap,
              top,
              scrolled,
              shown,
              focused,
              focus_width,
              focus_height| {
            let Some(window) = weak.upgrade() else { return };
            // Ignore trailing zero-geometry reports from the closing fullscreen
            // `ParticipantGrid` once `stage-full-active` has already cleared.
            if columns <= 0
                && width <= 0.0
                && height <= 0.0
                && focused < 0
                && !window.get_stage_full_active()
            {
                return;
            }
            let tiles = Tiles {
                columns: columns.max(0) as u32,
                width,
                height,
                gap,
                top,
                scrolled,
                shown,
                focused: usize::try_from(focused).ok(),
                focus_width,
                focus_height,
            };
            if let Ok(mut adapter) = state.try_borrow_mut() {
                pending_tiles.set(None);
                apply_call_tiles(&mut adapter, &window, tiles);
            } else if pending_tiles.replace(Some(tiles)).is_none() {
                // Property changes during a refresh can synchronously report
                // layout while the adapter is still borrowed.
                let (state, weak, pending) =
                    (Rc::downgrade(&state), weak.clone(), pending_tiles.clone());
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let (Some(state), Some(window), Some(tiles)) =
                        (state.upgrade(), weak.upgrade(), pending.take())
                    {
                        apply_call_tiles(&mut state.borrow_mut(), &window, tiles);
                    }
                });
            }
        },
    );
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_focus_tile(move |slot| {
        let Some(window) = weak.upgrade() else { return };
        let Ok(mut adapter) = state.try_borrow_mut() else {
            return;
        };
        let adapter = &mut *adapter;
        let voice = &adapter.app.state.voice;
        let is_dm_call = voice
            .room
            .as_deref()
            .and_then(|id| adapter.app.state.rooms.iter().find(|r| r.id == id))
            .is_some_and(|r| r.direct && r.capabilities.dm_calls);
        let stage = Stage {
            participants: &voice.participants,
            sharing: voice.sharing.is_some(),
            watching: &voice.watching,
            include_unwatched_streams: is_dm_call,
        };
        let requested = usize::try_from(slot)
            .ok()
            .and_then(|slot| stage.focus_at(slot));
        if slot >= 0 && requested.is_none() {
            return;
        }
        let grid = is_dm_call && requested.is_none();
        if adapter.call_focus == requested && (!is_dm_call || grid == window.get_voice_grid_mode())
        {
            return;
        }
        let prev = match &adapter.call_focus {
            Some(super::tiles::Focus::Stream(s)) => Some(s.clone()),
            _ => None,
        };
        if is_dm_call {
            window.set_voice_grid_mode(grid);
        }
        adapter.call_focus = requested;
        adapter.show_stage(&window);
        let focus_user = match &adapter.call_focus {
            Some(super::tiles::Focus::Stream(u)) => Some(u.clone()),
            _ => None,
        };
        if prev == focus_user {
            return;
        }
        let effects = adapter
            .app
            .dispatch(Action::Voice(voice::Command::FocusStream(focus_user)));
        adapter.execute(effects);
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_camera(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let id = usize::try_from(index).ok().and_then(|index| {
            let adapter = state.borrow();
            adapter
                .app
                .state
                .voice
                .cameras
                .get(index)
                .map(|device| device.id.clone())
        });
        if let Some(id) = id {
            let mut adapter = state.borrow_mut();
            adapter.action(&window, Action::Voice(voice::Command::Camera(id)));
            if adapter.camera_test_wanted
                || adapter.camera_test.is_some()
                || adapter.camera_test_opening.is_some()
            {
                adapter.stop_camera_test(Some(&window), true);
                start_camera_test(&mut adapter, &window);
            }
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_test_camera(move |on| {
        let Some(window) = weak.upgrade() else { return };
        let mut adapter = state.borrow_mut();
        window.set_camera_note(SharedString::default());
        if on {
            adapter.stop_camera_test(Some(&window), false);
            adapter.camera_test_wanted = true;
            start_camera_test(&mut adapter, &window);
        } else {
            adapter.stop_camera_test(Some(&window), false);
        }
    });
    let state = adapter.clone();
    window.on_metering(move |on| {
        let mut adapter = state.borrow_mut();
        let microphone = adapter.app.state.voice.microphone.clone();
        adapter.meter = on.then(|| InputMeter::start(microphone.as_deref()));
    });
    // The level skips the application state, which would redraw far more than the meter.
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_meter_tick(move || {
        if let (Some(window), Some(meter)) = (weak.upgrade(), &state.borrow().meter) {
            window.set_input_level(meter.level());
            window.set_meter_note(SharedString::from(if !meter::AVAILABLE {
                super::i18n::tr(
                    "The level meter isn't available on this system yet.",
                    "Индикатор уровня громкости пока недоступен в этой системе.",
                )
            } else if meter.failed() {
                super::i18n::tr(
                    "Yapfast can't read this microphone. Check that it's connected, or choose another.",
                    "Yapfast не может получить звук с этого микрофона. Проверьте подключение или выберите другой.",
                )
            } else {
                ""
            }));
        }
    });
    #[cfg(feature = "discord")]
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_test_mic(move |on| {
            let mut adapter = state.borrow_mut();
            adapter.mic_test = None;
            if on {
                if adapter.app.state.voice.active() {
                    let was_deafened = adapter.app.state.voice.deafened;
                    adapter.mic_test_saved_deafen = Some(was_deafened);
                    if !was_deafened && let Some(window) = weak.upgrade() {
                        adapter.action(&window, Action::Voice(voice::Command::Deafen(true)));
                    }
                }
                let microphone = adapter.app.state.voice.microphone.clone();
                let speaker = adapter.app.state.voice.speaker.clone();
                adapter.mic_test = Some(yapfast_core::discord_audio::MicTest::start(
                    microphone.as_deref(),
                    speaker.as_deref(),
                ));
            } else if let Some(was_deafened) = adapter.mic_test_saved_deafen.take()
                && !was_deafened
                && adapter.app.state.voice.active()
                && adapter.app.state.voice.deafened
                && let Some(window) = weak.upgrade()
            {
                adapter.action(&window, Action::Voice(voice::Command::Deafen(false)));
            }
        });
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_mic_test_tick(move || {
            if let (Some(window), Some(test)) = (weak.upgrade(), &state.borrow().mic_test) {
                window.set_mic_test_level(test.level().max(-100.0));
                window.set_mic_test_sending(test.sending());
                window.set_mic_test_note(SharedString::from(
                    if !yapfast_core::discord_audio::AVAILABLE {
                        super::i18n::tr(
                            "Microphone loopback isn't available on this system yet.",
                            "Локальная проверка микрофона пока недоступна в этой системе.",
                        )
                    } else if test.failed() {
                        super::i18n::tr(
                            "Yapfast couldn't open the microphone or speakers for loopback. Check your audio devices.",
                            "Yapfast не удалось открыть микрофон или динамики для проверки. Проверьте аудиоустройства.",
                        )
                    } else {
                        ""
                    },
                ));
            }
        });
        let state = adapter.clone();
        window.on_gate_metering(move |on| {
            let mut adapter = state.borrow_mut();
            let microphone = adapter.app.state.voice.microphone.clone();
            adapter.gate_meter = None;
            adapter.gate_meter =
                on.then(|| yapfast_core::discord_audio::GateMeter::start(microphone.as_deref()));
        });
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_gate_meter_tick(move || {
            if let (Some(window), Some(meter)) = (weak.upgrade(), &state.borrow().gate_meter) {
                window.set_gate_level(meter.level().max(-100.0));
                window.set_gate_sending(meter.sending());
                window.set_gate_meter_note(SharedString::from(
                    if !yapfast_core::discord_audio::AVAILABLE {
                        super::i18n::tr(
                            "Discord voice and its level aren't available on this system yet.",
                            "Голосовой чат Discord и индикатор уровня пока недоступны в этой системе.",
                        )
                    } else if meter.failed() {
                        super::i18n::tr(
                            "Yapfast can't read this microphone. Check that it's connected, or choose another.",
                            "Yapfast не может получить звук с этого микрофона. Проверьте подключение или выберите другой.",
                        )
                    } else {
                        ""
                    },
                ));
            }
        });
    }
}

#[cfg(feature = "discord")]
thread_local! {
    /// What the share menu lists to share, in its order.
    static SHAREABLE: RefCell<Vec<yapfast_core::stream_worker::Source>> = const { RefCell::new(Vec::new()) };
}

/// Puts the cursor at a byte offset in the channel's composer, or the
/// thread's beside it, and the keyboard there.
fn pick_editor_media(adapter: &Rc<RefCell<Adapter>>, slot: Option<i32>) {
    let epoch = adapter.borrow().editor_media_epoch;
    let weak = Rc::downgrade(adapter);
    adapter.borrow_mut().dialog(async move {
        let picker = rfd::AsyncFileDialog::new();
        let picker = if slot.is_some() {
            picker.add_filter(
                super::i18n::tr("Audio", "Аудио"),
                &["wav", "ogg", "opus", "mp3", "flac"],
            )
        } else {
            picker.add_filter(super::i18n::tr("Fonts", "Шрифты"), &["ttf", "otf", "ttc"])
        };
        let (Some(file), Some(adapter)) = (picker.pick_file().await, weak.upgrade()) else {
            return;
        };
        let mut adapter = adapter.borrow_mut();
        if adapter.editor_media_epoch != epoch {
            return;
        }
        let Some(window) = adapter.window.upgrade() else {
            return;
        };
        if let Some(slot) = slot {
            adapter.pick_theme_sound(&window, slot, file.path());
        } else {
            adapter.pick_theme_font(&window, file.path());
        }
    });
}

fn place_composer_caret(window: &YapfastWindow, (aside, caret): (bool, usize)) {
    let caret = i32::try_from(caret).unwrap_or(i32::MAX);
    if aside {
        window.invoke_place_aside_composer_caret(caret);
    } else {
        window.invoke_place_composer_caret(caret);
        window.invoke_focus_composer();
    }
}

/// The text and cursor of the channel's composer, or of the thread's beside
/// it with `aside`: the `:name` and `@` or `#` words it suggests for.
fn composer_caret(
    adapter: &mut Adapter,
    window: &YapfastWindow,
    text: &str,
    offset: i32,
    aside: bool,
) {
    // The cursor moves before the edit is reported; take the text first, so the
    // refresh below doesn't put back the text before it.
    if aside {
        if adapter.app.state.aside_draft() != text {
            adapter.action(window, Action::SetAsideDraft(text.to_owned()));
        }
    } else if adapter.app.state.draft() != text {
        adapter.action(window, Action::SetDraft(text.to_owned()));
    }
    let offset = usize::try_from(offset).ok();
    if !aside {
        adapter.caret = adapter.app.state.selected.clone().zip(offset);
    }
    // Suggestions follow the composer typed in last, as do what was closed.
    if adapter.suggesting_aside != aside {
        adapter.suggesting_aside = aside;
        adapter.mention_dismissed = None;
        adapter.emoji_dismissed = None;
        window.set_suggesting_aside(aside);
    }
    // The `:name` word, unless its suggestions were closed.
    let word = offset.and_then(|offset| emoji::query(text, offset));
    if word.is_none() {
        adapter.emoji_dismissed = None;
    }
    let word = word
        .filter(|(at, _)| adapter.emoji_dismissed != Some(*at))
        .map(|(at, name)| (at, name.to_owned()));
    if adapter.emoji_word != word {
        adapter.emoji_word = word;
        window.set_emoji_suggestion_index(0);
        adapter.show_emoji_suggestions(window);
        // Custom emoji show their pictures once they arrive.
        let wanted: Vec<String> = adapter
            .app
            .usable_emoji()
            .into_iter()
            .flat_map(|set| set.emoji)
            .filter(|custom| {
                let key = emoji::custom_key(custom);
                !adapter.app.state.pictures.contains_key(&custom.picture)
                    && adapter
                        .models
                        .emoji_suggestions
                        .iter()
                        .any(|cell| cell.key == key)
            })
            .map(|custom| custom.picture)
            .collect();
        if !wanted.is_empty() {
            adapter.action(window, Action::LoadPictures(wanted));
        }
    }
    // An app command's option offers its own people, roles and channels.
    let commanding = !aside && adapter.app.state.command_draft().is_some();
    let found = offset
        .filter(|_| !commanding)
        .and_then(|offset| mention::query(text, offset));
    if found.is_none() {
        adapter.mention_dismissed = None;
    }
    let found = found.filter(|(at, _, _)| adapter.mention_dismissed != Some(*at));
    adapter.mention_at = found.map(|(at, _, _)| at);
    let query = found.map(|(_, sigil, query)| (sigil, query.to_owned()));
    if adapter.app.state.mention_query != query {
        window.set_mention_index(0);
        adapter.action(window, Action::MentionQuery(query));
    }
}

/// Films with the chosen camera into the voice settings' preview off the UI thread,
/// cancelling or dropping obsolete completions if settings close or the surface pauses.
pub(super) fn start_camera_test(adapter: &mut Adapter, window: &YapfastWindow) {
    if super::SURFACE_PAUSED.get() {
        return;
    }
    let scale = window.window().scale_factor();
    let feed = yapfast_core::picture::Feed::new();
    feed.set_frame_wake(adapter.stream_wake.clone());
    feed.show_at(Some(((400.0 * scale) as u32, (225.0 * scale) as u32)));
    let camera_id = adapter.app.state.voice.camera.clone();
    adapter.camera_test_gen = adapter.camera_test_gen.wrapping_add(1).max(1);
    let generation = adapter.camera_test_gen;
    adapter.camera_test_opening = Some(generation);
    let sink = Box::new(feed.sink());
    let opening = adapter
        .runtime
        .spawn_blocking(move || yapfast_core::camera::Camera::open(camera_id.as_deref(), sink));
    let weak_adapter = adapter.weak.clone();
    let weak_window = window.as_weak();
    let _ = slint::spawn_local(async move {
        let opened = opening.await;
        let Some(adapter_rc) = weak_adapter.upgrade() else {
            if let Ok(Ok(camera)) = opened {
                std::thread::spawn(move || drop(camera));
            }
            return;
        };
        let mut adapter = adapter_rc.borrow_mut();
        let still_valid = adapter.camera_test_gen == generation
            && adapter.camera_test_opening == Some(generation)
            && !super::SURFACE_PAUSED.get()
            && weak_window.upgrade().is_some_and(|w| w.get_settings_open());
        if adapter.camera_test_opening == Some(generation) {
            adapter.camera_test_opening = None;
        }
        match opened {
            Ok(Ok(camera)) if still_valid => {
                adapter.camera_test = Some((camera, feed));
                adapter.sync_high_res_timer();
            }
            Ok(Ok(camera)) => {
                // Settings closed, preview stopped, or window minimized while opening:
                // release the opened camera off the UI thread.
                feed.set_frame_wake(None);
                feed.show_at(None);
                feed.release();
                drop(adapter.runtime.spawn_blocking(move || drop(camera)));
                adapter.sync_high_res_timer();
            }
            Ok(Err(error)) if still_valid => {
                feed.set_frame_wake(None);
                feed.show_at(None);
                feed.release();
                if let Some(window) = weak_window.upgrade() {
                    let msg = if super::i18n::is_ru() {
                        format!("Не удалось открыть камеру: {error}")
                    } else {
                        format!("Could not open camera: {error}")
                    };
                    window.set_camera_note(msg.into());
                }
                adapter.sync_high_res_timer();
            }
            Err(_) if still_valid => {
                feed.set_frame_wake(None);
                feed.show_at(None);
                feed.release();
                if let Some(window) = weak_window.upgrade() {
                    window.set_camera_note(
                        super::i18n::tr(
                            "Camera preview initialization failed.",
                            "Не удалось запустить предпросмотр камеры.",
                        )
                        .into(),
                    );
                }
                adapter.sync_high_res_timer();
            }
            _ => {
                feed.set_frame_wake(None);
                feed.show_at(None);
                feed.release();
            }
        }
    });
}

#[derive(PartialEq, Eq)]
struct FeedPlacement {
    feed: yapfast_core::picture::Feed,
    index: usize,
    shown_at: Option<(u32, u32)>,
    large: bool,
}

#[derive(PartialEq)]
struct VideoPlacementKey {
    placement_epoch: u64,
    dm_large: Option<usize>,
    fullscreen: bool,
    voice_active: bool,
    grid_shown: bool,
    pip_shown: bool,
    pip_person: i32,
    scale_bits: u32,
    tiles: Option<super::tiles::Tiles>,
    before: usize,
    feeds: Vec<FeedPlacement>,
}

/// Captures the inputs that affect `place_videos` so unchanged stream ticks skip
/// redundant layout work. Returns `None` when no participant has a camera feed.
fn video_placement_key(
    adapter: &Adapter,
    window: &YapfastWindow,
    grid_shown: bool,
    pip_shown: bool,
) -> Option<VideoPlacementKey> {
    let voice = &adapter.app.state.voice;
    if !voice.participants.iter().any(|p| p.video.is_some()) {
        return None;
    }
    let is_dm_call = voice
        .room
        .as_deref()
        .and_then(|id| adapter.app.state.rooms.iter().find(|r| r.id == id))
        .is_some_and(|r| r.direct && r.capabilities.dm_calls);
    let before = Stage {
        participants: &voice.participants,
        sharing: voice.sharing.is_some(),
        watching: &voice.watching,
        include_unwatched_streams: is_dm_call,
    }
    .before();
    let feeds = voice
        .participants
        .iter()
        .enumerate()
        .filter_map(|(index, person)| {
            let feed = person.video.as_ref()?;
            Some(FeedPlacement {
                feed: feed.clone(),
                index,
                shown_at: feed.shown_at(),
                large: feed.shown_large(),
            })
        })
        .collect();
    Some(VideoPlacementKey {
        placement_epoch: adapter.video_placement_epoch.get(),
        dm_large: large_only_slot(window),
        fullscreen: window.get_stage_full_active(),
        voice_active: voice.active(),
        grid_shown,
        pip_shown,
        pip_person: window.get_pip_person(),
        scale_bits: window.window().scale_factor().to_bits(),
        tiles: adapter.tiles,
        before,
        feeds,
    })
}

fn apply_call_tiles(adapter: &mut Adapter, window: &YapfastWindow, tiles: Tiles) {
    adapter.tiles = Some(tiles);
    let visible = !window.get_stream_surface_hidden()
        && !window.window().is_minimized()
        && !super::SURFACE_PAUSED.get();
    let grid_shown = visible && window.get_grid_shown();
    let pip_shown = visible && window.get_pip_shown();
    place_videos(adapter, window, grid_shown, pip_shown);
    let voice = &adapter.app.state.voice;
    if (grid_shown || pip_shown)
        && (voice.sharing.is_some()
            || !voice.watching.is_empty()
            || voice.participants.iter().any(|p| p.video.is_some()))
    {
        adapter.stream_refresh_needed.set(true);
        if let Some(wake) = &adapter.stream_wake {
            wake();
        }
    }
}

fn valid_stream_target(voice: &voice::State, target: &str) -> bool {
    if target == "__local__" {
        voice.sharing.is_some()
    } else {
        voice.watching.iter().any(|watch| watch.user == target)
    }
}
/// Fullscreen has no participant strip. The preceding grid's geometry may
/// still be queued while the fullscreen delegate is being constructed.
fn large_only_slot(window: &YapfastWindow) -> Option<usize> {
    if window.get_stage_full_active() {
        return usize::try_from(window.get_call_focus())
            .ok()
            .or_else(|| usize::try_from(window.get_single_watched_slot()).ok());
    }
    dm_large_slot(window)
}
fn dm_large_slot(window: &YapfastWindow) -> Option<usize> {
    if !window.get_dm_call_mode() || window.get_compact_call() {
        return None;
    }
    usize::try_from(window.get_call_focus()).ok().or_else(|| {
        (!window.get_voice_grid_mode() || window.get_stage_full_active())
            .then(|| usize::try_from(window.get_single_watched_slot()).ok())
            .flatten()
    })
}

/// Tells each camera in the call where its tile shows, or that it doesn't,
/// so pictures are made only for tiles in sight, at their size, and
/// whether it's the tile in focus. With the call off screen, the camera in
/// the corner shows there.
fn place_videos(adapter: &Adapter, window: &YapfastWindow, grid_shown: bool, pip_shown: bool) {
    let voice = &adapter.app.state.voice;
    let shown = grid_shown && voice.active();
    let scale = window.window().scale_factor();
    let corner = usize::try_from(window.get_pip_person())
        .ok()
        .filter(|_| pip_shown && voice.active());
    let pixels = |side: f32| (side * scale).round() as u32;
    // Shared screens take the grid's first places.
    let is_dm_call = voice
        .room
        .as_deref()
        .and_then(|id| adapter.app.state.rooms.iter().find(|r| r.id == id))
        .is_some_and(|r| r.direct && r.capabilities.dm_calls);
    let before = Stage {
        participants: &voice.participants,
        sharing: voice.sharing.is_some(),
        watching: &voice.watching,
        include_unwatched_streams: is_dm_call,
    }
    .before();
    for (index, person) in voice.participants.iter().enumerate() {
        if let Some(feed) = &person.video {
            let at = if corner == Some(index) {
                Some((pixels(PIP_WIDTH), pixels(PIP_HEIGHT)))
            } else if shown && large_only_slot(window).is_none_or(|slot| slot == index + before) {
                match adapter.tiles {
                    Some(tiles) if tiles.columns > 0 || tiles.focused.is_some() => {
                        tiles.shown_at(index + before, scale)
                    }
                    _ if !window.get_stage_full_active() => {
                        Some((pixels(420.0).max(2), pixels(236.0).max(2)))
                    }
                    _ => None,
                }
            } else {
                None
            };
            if at.is_none()
                && adapter
                    .models
                    .participant_frames
                    .row_data(index)
                    .is_some_and(|img| img.size().width > 0)
            {
                adapter
                    .models
                    .participant_frames
                    .set_row_data(index, Default::default());
            }
            let large = at.is_some()
                && corner != Some(index)
                && shown
                && adapter
                    .tiles
                    .is_some_and(|tiles| tiles.focused == Some(index + before));
            if at.is_some() {
                feed.show_at(at);
                feed.show_large(large);
                feed.set_frame_wake(adapter.stream_wake.clone());
            } else {
                adapter.suspend_camera(feed);
            }
        }
    }
}

/// The corner's size, as StreamPip draws it.
const PIP_WIDTH: f32 = 320.0;
const PIP_HEIGHT: f32 = 180.0;

/// Opens a web page in the browser. Only web pages open: a message can't
/// start other programs.
/// The web address a link in a message leads to: a masked link's, behind
/// the question asked before leaving. A mention or Yapfast's own link has none.
pub(super) fn web_address(link: &str) -> Option<&str> {
    let link = links::masked(link).unwrap_or(link);
    (links::openable(link) && mention::target(link).is_none()).then_some(link)
}

/// What opening one of Discord's own links does. A profile link anchors
/// its card to the clicked words, or the pointer, as a mention does.
#[cfg(feature = "discord")]
fn discord_link_action(window: &YapfastWindow, route: discord::DiscordRoute) -> Action {
    match route {
        discord::DiscordRoute::Invite { code } => Action::OpenInviteLink(code),
        discord::DiscordRoute::Authorize { query } => Action::OpenOAuthLink(query),
        discord::DiscordRoute::Gift { code } => Action::OpenGiftLink(code),
        discord::DiscordRoute::Event { guild, event } => Action::OpenEventLink { guild, event },
        discord::DiscordRoute::DirectMessages => Action::Navigate(Navigation::DirectMessages),
        discord::DiscordRoute::Server { guild } => {
            Action::Navigate(Navigation::Server(discord::server_id(&guild)))
        }
        discord::DiscordRoute::Channel { guild, channel } => {
            Action::Open(discord::room_id(&guild, &channel))
        }
        discord::DiscordRoute::Message {
            guild,
            channel,
            message,
        } => Action::JumpInRoom {
            room: discord::room_id(&guild, &channel),
            item: format!("d:{message}"),
        },
        discord::DiscordRoute::User { user } => {
            if let Some(rect) = i_slint_core::yapfast_selection::clicked_link() {
                window.invoke_anchor_link(
                    rect.origin.x,
                    rect.origin.y,
                    rect.size.width,
                    rect.size.height,
                );
            }
            window.set_profile_at_pointer(true);
            Action::ShowProfile { user, large: false }
        }
    }
}

fn open_web_page(link: &str) {
    if links::openable(link) {
        super::browser::open(link);
    }
}

/// The least time between two reports of what's in view, or of the pictures
/// asked for, so scrolling sends one report per this much.
const REPORT_SPACING: Duration = Duration::from_millis(50);

/// How long to wait before a report, noting it as made then: no time after
/// a quiet spell, so a channel just shown asks for its previews and avatars
/// at once, else until [`REPORT_SPACING`] after the last. Even no time
/// gathers everything the current layout asks for.
fn report_delay(last: &Cell<Option<std::time::Instant>>) -> Duration {
    let now = std::time::Instant::now();
    let delay = last.get().map_or(Duration::ZERO, |last| {
        REPORT_SPACING.saturating_sub(now.saturating_duration_since(last))
    });
    last.set(Some(now + delay));
    delay
}

fn is_windows_reserved_stem(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_attachment_filename(raw: &str) -> String {
    const MAX_FILENAME_CHARS: usize = 180;
    const MAX_EXT_CHARS: usize = 16;

    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut clean: String = leaf
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !links::hidden(c)
                && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();
    while clean.starts_with(['.', ' ']) {
        clean.remove(0);
    }
    while clean.ends_with(['.', ' ']) {
        clean.pop();
    }
    if clean.is_empty() {
        return "attachment".into();
    }
    if clean.chars().count() > MAX_FILENAME_CHARS {
        let truncated = if let Some((stem, ext)) = clean.rsplit_once('.')
            && !stem.is_empty()
            && !ext.is_empty()
            && ext.chars().count() <= MAX_EXT_CHARS
        {
            let keep = MAX_FILENAME_CHARS.saturating_sub(1 + ext.chars().count());
            let mut short_stem: String = stem.chars().take(keep).collect();
            while short_stem.ends_with(['.', ' ']) {
                short_stem.pop();
            }
            if short_stem.is_empty() {
                format!("attachment.{ext}")
            } else {
                format!("{short_stem}.{ext}")
            }
        } else {
            let mut short: String = clean.chars().take(MAX_FILENAME_CHARS).collect();
            while short.ends_with(['.', ' ']) {
                short.pop();
            }
            if short.is_empty() {
                "attachment".into()
            } else {
                short
            }
        };
        clean = truncated;
    }
    let stem = clean.split('.').next().unwrap_or(&clean);
    if is_windows_reserved_stem(stem) {
        clean.insert(0, '_');
    }
    clean
}

/// A name style's colours, written as hex joined by commas.
fn key_colours(key: &str) -> Vec<u32> {
    key.split(',')
        .filter_map(|hex| u32::from_str_radix(hex.trim().trim_start_matches('#'), 16).ok())
        .collect()
}

/// Invalidates every UI cache affected by `Role colours everywhere` settings
/// so toggling the master switch or any sub-option updates live immediately.
fn invalidate_role_color_caches(adapter: &mut Adapter) {
    adapter.restyle = true;
    adapter.aside_restyle = true;
    adapter.topic_shown = None;
    adapter.guidelines_shown = None;
    adapter.account_profile_shown = None;
    adapter.members_shown = None;
    adapter.sidebar = None;
    adapter.threads_shown = None;
    adapter.forum_shown = None;
    adapter.search_found_members_sig = 0;
    adapter.pins_row_sigs.clear();
    adapter.search_row_sigs.clear();
    adapter.models.pins.set_vec(Vec::new());
    adapter.models.search_results.set_vec(Vec::new());
}

/// Maximum target dimensions for non-focused tiles in the call strip.
const STRIP_BOUNDS: (u32, u32) = (640, 360);
/// Maximum target dimensions for Picture-in-Picture stream tiles.
const PIP_BOUNDS: (u32, u32) = (960, 540);
/// Maximum target dimensions per stream when multiple streams share the grid.
const MULTI_GRID_BOUNDS: (u32, u32) = (1920, 1080);

fn fill_stream_frame(
    frames: &yapfast_core::frames::Frames,
    pool: &mut FramePool,
    max_size: Option<(u32, u32)>,
    rgba_scratch: &mut Vec<u8>,
    force_current: bool,
) -> Option<(slint::Image, bool)> {
    let filled = if force_current || pool.bounds_changed(max_size) || pool.frames_changed(frames) {
        frames
            .take_stream(|w, h, pixels, pic| pool.fill(w, h, pixels, pic, max_size, rgba_scratch))
            .or_else(|| {
                frames.current_stream(|w, h, pixels, pic| {
                    pool.fill(w, h, pixels, pic, max_size, rgba_scratch)
                })
            })
    } else {
        frames.take_stream(|w, h, pixels, pic| pool.fill(w, h, pixels, pic, max_size, rgba_scratch))
    };
    if filled.is_some() {
        pool.note_frames(frames);
    }
    filled
}

/// Five recycled buffers avoid CoW reallocations in `make_mut_bytes()` across
/// Slint/Skia, D3D12 uploads, popout, and the async converter at 60+ FPS while
/// cutting per-stream CPU RGBA pool memory in half.
const FRAME_POOL_SLOTS: usize = 5;

#[derive(Default)]
pub(super) struct FramePool {
    slots: [Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>; FRAME_POOL_SLOTS],
    next: usize,
    last_target: Option<(u32, u32)>,
    last_bounds: Option<Option<(u32, u32)>>,
    last_frames_ptr: usize,
}

impl FramePool {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn clear(&mut self) {
        self.slots = std::array::from_fn(|_| None);
        self.next = 0;
        self.last_target = None;
        self.last_bounds = None;
        self.last_frames_ptr = 0;
    }

    fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
            && self.last_target.is_none()
            && self.last_bounds.is_none()
    }

    fn bounds_changed(&self, max_size: Option<(u32, u32)>) -> bool {
        self.last_bounds != Some(max_size)
    }

    fn frames_changed(&self, frames: &yapfast_core::frames::Frames) -> bool {
        self.last_frames_ptr != std::ptr::from_ref(frames) as usize
    }

    fn note_frames(&mut self, frames: &yapfast_core::frames::Frames) {
        self.last_frames_ptr = std::ptr::from_ref(frames) as usize;
    }

    fn fill_buffer(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        picture: Option<yapfast_core::picture::I420<'_>>,
        max_size: Option<(u32, u32)>,
        rgba_scratch: &mut Vec<u8>,
    ) -> (slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool) {
        let (dst_width, dst_height) = match (picture.is_some(), max_size) {
            (true, Some(bounds)) => yapfast_core::picture::fit(width, height, bounds),
            _ => (width, height),
        };
        let scaled = (dst_width, dst_height) != (width, height);
        if self.last_target != Some((dst_width, dst_height)) {
            // Drop buffers from the previous target size at once on resize/focus switch.
            self.slots = std::array::from_fn(|_| None);
            self.next = 0;
            self.last_target = Some((dst_width, dst_height));
        }
        self.last_bounds = Some(max_size);
        let slot = self.next;
        self.next = (self.next + 1) % FRAME_POOL_SLOTS;
        let mut buffer = match self.slots[slot].take() {
            Some(existing) if existing.width() == dst_width && existing.height() == dst_height => {
                existing
            }
            _ => slint::SharedPixelBuffer::new(dst_width, dst_height),
        };
        if let Some(picture) = picture {
            picture.to_rgba(rgba_scratch, buffer.make_mut_bytes(), dst_width, dst_height);
        } else {
            let dst = buffer.make_mut_bytes();
            if dst.len() == pixels.len() {
                dst.copy_from_slice(pixels);
            } else {
                buffer = slint::SharedPixelBuffer::clone_from_slice(pixels, width, height);
            }
        }
        let out = buffer.clone();
        self.slots[slot] = Some(buffer);
        (out, scaled)
    }

    pub(super) fn fill(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        picture: Option<yapfast_core::picture::I420<'_>>,
        max_size: Option<(u32, u32)>,
        rgba_scratch: &mut Vec<u8>,
    ) -> (slint::Image, bool) {
        let opaque_i420 = picture.is_some();
        let (buffer, scaled) =
            self.fill_buffer(width, height, pixels, picture, max_size, rgba_scratch);
        let image = if opaque_i420 {
            slint::Image::from_rgba8_premultiplied(buffer)
        } else {
            slint::Image::from_rgba8(buffer)
        };
        (image, scaled)
    }
}

fn make_stream_wake(
    weak: &slint::Weak<YapfastWindow>,
    pending: &Arc<std::sync::atomic::AtomicBool>,
) -> Arc<dyn Fn() + Send + Sync> {
    let weak = weak.clone();
    let pending = pending.clone();
    Arc::new(move || {
        if !pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let weak = weak.clone();
            let pending_in_loop = pending.clone();
            if slint::invoke_from_event_loop(move || {
                pending_in_loop.store(false, std::sync::atomic::Ordering::Release);
                if let Some(window) = weak.upgrade() {
                    window.invoke_stream_tick();
                }
            })
            .is_err()
            {
                pending.store(false, std::sync::atomic::Ordering::Release);
            }
        }
    })
}

/// Converts packed I420 stream frames into recycled RGBA `SharedPixelBuffer`s
/// off the Slint UI thread and notifies the UI as soon as each frame is ready.
type ReadyStreamFrame =
    Arc<std::sync::Mutex<Option<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool)>>>;

const PAUSE_RECLAIM_GRACE: Duration = Duration::from_secs(2);

struct ConverterState {
    revision: u64,
    bounds: Option<(u32, u32)>,
    force_current: bool,
    paused: bool,
    stop: bool,
}

struct ConverterControl {
    state: std::sync::Mutex<ConverterState>,
    cv: std::sync::Condvar,
}

type StreamWake = Arc<dyn Fn() + Send + Sync>;
#[derive(Default)]
pub(super) struct Converters {
    #[cfg(test)]
    pub(super) test_event_loop: bool,
    share: Option<AsyncStreamConverter>,
    watch: std::collections::HashMap<String, AsyncStreamConverter>,
}
impl Converters {
    pub(super) fn count(&self) -> usize {
        self.watch.len() + usize::from(self.share.is_some())
    }
    fn route(&self, wake: StreamWake) {
        for job in self.share.iter().chain(self.watch.values()) {
            *job.route.lock().unwrap_or_else(|err| err.into_inner()) = wake.clone();
            job.update_target(None, true);
        }
    }
    pub(super) fn detach(&mut self, voice: &voice::State, pop: &super::popout::PopoutManager) {
        let target = pop.active_target();
        if target != Some("__local__") {
            self.share = None;
        }
        self.watch.retain(|id, _| Some(id.as_str()) == target);
        let (Some(id), Some(wake)) = (target, pop.wake()) else {
            return;
        };
        let frames = if id == "__local__" {
            voice.sharing.as_ref().map(|s| &s.frames)
        } else {
            voice
                .watching
                .iter()
                .find(|w| w.user == id)
                .and_then(|w| w.frames.as_ref())
        };
        let Some(frames) = frames else {
            *self = Self::default();
            return;
        };
        if id == "__local__" {
            frames.set_preview_demand(true, false);
        } else {
            frames.set_watch_visible(true);
        }
        let job = if id == "__local__" {
            self.share.as_ref()
        } else {
            self.watch.get(id)
        };
        if job.is_some_and(|j| j.same_frames(frames)) {
            self.route(wake);
            return;
        }
        let job = AsyncStreamConverter::start(frames.clone(), None, wake);
        if id == "__local__" {
            self.share = Some(job);
        } else {
            self.watch.insert(id.into(), job);
        }
    }
    pub(super) fn pop_frame(&self, id: &str) -> Option<slint::Image> {
        if id == "__local__" {
            self.share.as_ref()
        } else {
            self.watch.get(id)
        }?
        .take_ready()
    }
}

struct AsyncStreamConverter {
    refill_pending: bool,
    route: Arc<std::sync::Mutex<StreamWake>>,
    frames: Arc<yapfast_core::frames::Frames>,
    control: Arc<ConverterControl>,
    ready: ReadyStreamFrame,
    alive: Arc<std::sync::atomic::AtomicBool>,
    reclaimed_for_pause: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    paused_loop_iters: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    reclaim_count: Arc<std::sync::atomic::AtomicU64>,
}

impl AsyncStreamConverter {
    fn start(
        frames: Arc<yapfast_core::frames::Frames>,
        initial_bounds: Option<(u32, u32)>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::start_with_grace(frames, initial_bounds, wake, PAUSE_RECLAIM_GRACE)
    }

    fn start_with_grace(
        frames: Arc<yapfast_core::frames::Frames>,
        initial_bounds: Option<(u32, u32)>,
        wake: Arc<dyn Fn() + Send + Sync>,
        pause_grace: Duration,
    ) -> Self {
        let control = Arc::new(ConverterControl {
            state: std::sync::Mutex::new(ConverterState {
                revision: 0,
                bounds: initial_bounds,
                force_current: true,
                paused: false,
                stop: false,
            }),
            cv: std::sync::Condvar::new(),
        });
        let ready = Arc::new(std::sync::Mutex::new(None));
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reclaimed_for_pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(test)]
        let paused_loop_iters = Arc::new(std::sync::atomic::AtomicU64::new(0));
        #[cfg(test)]
        let reclaim_count = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let route = Arc::new(std::sync::Mutex::new(wake));
        let worker_route = route.clone();
        let worker_frames = frames.clone();
        let worker_control = control.clone();
        let worker_ready = ready.clone();
        let worker_alive = alive.clone();
        let worker_reclaimed = reclaimed_for_pause.clone();
        #[cfg(test)]
        let worker_paused_iters = paused_loop_iters.clone();
        #[cfg(test)]
        let worker_reclaims = reclaim_count.clone();

        let spawned = std::thread::Builder::new()
            .name("yapfast-stream-convert".into())
            .spawn(move || {
                struct AliveGuard(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for AliveGuard {
                    fn drop(&mut self) {
                        self.0.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                worker_alive.store(true, std::sync::atomic::Ordering::Release);
                let _alive_guard = AliveGuard(worker_alive);

                yapfast_core::timer::boost_media_thread_priority();
                let mut pool = FramePool::new();
                let mut scratch = Vec::new();
                let mut last_converted = None::<std::time::Instant>;
                let mut paused_since = None::<std::time::Instant>;
                let mut cleaned_for_pause = false;
                let mut last_woke_fresh = false;
                let mut dropped_ready = 0u64;
                let mut last_drop_log = None::<std::time::Instant>;

                loop {
                    // Snapshot `wake_seq` BEFORE inspecting control flags or frames so a
                    // concurrent `update_target`, `set_paused`, or `stop` cannot be lost
                    // inside `wait_fresh_since`.
                    let start_wake = worker_frames.wake_seq();
                    let (target, force_requested, revision) = {
                        let mut st = worker_control
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        loop {
                            if st.stop {
                                return;
                            }
                            if !st.paused {
                                paused_since = None;
                                cleaned_for_pause = false;
                                worker_reclaimed.store(false, std::sync::atomic::Ordering::Release);
                                let target = st.bounds;
                                let force = std::mem::take(&mut st.force_current);
                                break (target, force, st.revision);
                            }
                            #[cfg(test)]
                            worker_paused_iters.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            last_converted = None;
                            let since = *paused_since.get_or_insert_with(std::time::Instant::now);
                            if !cleaned_for_pause {
                                let elapsed = since.elapsed();
                                if elapsed >= pause_grace {
                                    // Release control lock before reclaiming local buffers and
                                    // taking `worker_ready` to keep lock ordering strictly flat.
                                    drop(st);
                                    pool.clear();
                                    scratch.clear();
                                    scratch.shrink_to_fit();
                                    worker_ready
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                                        .take();
                                    cleaned_for_pause = true;
                                    worker_reclaimed
                                        .store(true, std::sync::atomic::Ordering::Release);
                                    #[cfg(test)]
                                    worker_reclaims
                                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    st = worker_control
                                        .state
                                        .lock()
                                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                                    continue;
                                }
                                let remaining = pause_grace.saturating_sub(elapsed);
                                let (guard, _) = worker_control
                                    .cv
                                    .wait_timeout(st, remaining)
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                                st = guard;
                            } else {
                                // Buffers already reclaimed for this pause interval: sleep until
                                // explicitly resumed or stopped. Incoming source frames never
                                // signal `worker_control.cv`.
                                st = worker_control
                                    .cv
                                    .wait(st)
                                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                            }
                        }
                    };
                    let force = force_requested || pool.bounds_changed(target);
                    let convert_started = std::time::Instant::now();
                    let filled = if force {
                        worker_frames
                            .take_stream(|w, h, pixels, pic| {
                                let opaque = pic.is_some();
                                let (buf, scaled) =
                                    pool.fill_buffer(w, h, pixels, pic, target, &mut scratch);
                                (buf, scaled, opaque)
                            })
                            .or_else(|| {
                                worker_frames.current_stream(|w, h, pixels, pic| {
                                    let opaque = pic.is_some();
                                    let (buf, scaled) =
                                        pool.fill_buffer(w, h, pixels, pic, target, &mut scratch);
                                    (buf, scaled, opaque)
                                })
                            })
                    } else {
                        worker_frames.take_stream(|w, h, pixels, pic| {
                            let opaque = pic.is_some();
                            let (buf, scaled) =
                                pool.fill_buffer(w, h, pixels, pic, target, &mut scratch);
                            (buf, scaled, opaque)
                        })
                    };
                    if let Some((buffer, scaled, opaque)) = filled {
                        if !scaled && scratch.capacity() > 0 {
                            scratch = Vec::new();
                        }
                        let convert_us = convert_started.elapsed().as_micros() as u64;
                        let now = std::time::Instant::now();
                        if let Some(prev) = last_converted.replace(now) {
                            let gap = now.saturating_duration_since(prev);
                            if gap >= Duration::from_millis(100) {
                                tracing::info!(
                                    target: "yapfast_stream",
                                    gap_ms = gap.as_millis() as u64,
                                    convert_us,
                                    woke_fresh = last_woke_fresh,
                                    dropped_ready,
                                    width = buffer.width(),
                                    height = buffer.height(),
                                    "UI stream converter gap >= 100ms"
                                );
                            }
                        }
                        let st = worker_control
                            .state
                            .lock()
                            .unwrap_or_else(|err| err.into_inner());
                        if st.stop || st.paused || st.revision != revision {
                            continue;
                        }
                        let replaced = worker_ready
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .replace((buffer, opaque));
                        drop(st);
                        if replaced.is_some() {
                            dropped_ready = dropped_ready.saturating_add(1);
                            if last_drop_log.is_none_or(|prev| {
                                now.saturating_duration_since(prev) >= Duration::from_secs(5)
                            }) {
                                last_drop_log = Some(now);
                                tracing::info!(
                                    target: "yapfast_stream",
                                    dropped_ready,
                                    "UI stream converter overwrote unread ready frame"
                                );
                            }
                        }
                        let notify = worker_route
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .clone();
                        notify();
                        continue;
                    }
                    last_woke_fresh =
                        worker_frames.wait_fresh_since(start_wake, Duration::from_millis(50));
                }
            });
        let thread = match spawned {
            Ok(handle) => {
                alive.store(true, std::sync::atomic::Ordering::Release);
                Some(handle)
            }
            Err(error) => {
                tracing::warn!(%error, "could not spawn async stream converter thread");
                None
            }
        };
        #[cfg(not(test))]
        let _ = thread;
        Self {
            refill_pending: true,
            route,
            frames,
            control,
            ready,
            alive,
            reclaimed_for_pause,
            #[cfg(test)]
            thread,
            #[cfg(test)]
            paused_loop_iters,
            #[cfg(test)]
            reclaim_count,
        }
    }

    fn same_frames(&self, frames: &Arc<yapfast_core::frames::Frames>) -> bool {
        Arc::ptr_eq(&self.frames, frames)
    }

    #[allow(dead_code)]
    fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::Acquire)
    }

    #[allow(dead_code)]
    fn has_reclaimed_for_pause(&self) -> bool {
        self.reclaimed_for_pause
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn set_paused(&self, paused: bool) {
        let should_wake = {
            let mut st = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let was_paused = st.paused;
            st.paused = paused;
            if was_paused != paused {
                st.revision = st.revision.wrapping_add(1);
            }
            if was_paused && !paused {
                st.force_current = true;
            }
            was_paused != paused
        };
        if should_wake {
            self.control.cv.notify_all();
            self.frames.wake_waiter();
        }
    }

    fn update_target(&self, target: Option<(u32, u32)>, force: bool) {
        let should_wake = {
            let mut st = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let resumed = std::mem::replace(&mut st.paused, false);
            let changed = st.bounds != target;
            st.bounds = target;
            if changed || resumed {
                st.revision = st.revision.wrapping_add(1);
                self.ready
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .take();
            }
            if changed || force || resumed {
                st.force_current = true;
                true
            } else {
                false
            }
        };
        if should_wake {
            self.control.cv.notify_all();
            self.frames.wake_waiter();
        }
    }

    fn take_ready(&self) -> Option<slint::Image> {
        let (buffer, opaque) = self
            .ready
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()?;
        Some(if opaque {
            slint::Image::from_rgba8_premultiplied(buffer)
        } else {
            slint::Image::from_rgba8(buffer)
        })
    }

    #[cfg(test)]
    fn stop_and_join(mut self) {
        {
            let mut st = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.stop = true;
        }
        self.control.cv.notify_all();
        self.frames.wake_waiter();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AsyncStreamConverter {
    fn drop(&mut self) {
        {
            let mut st = self
                .control
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.stop = true;
        }
        self.control.cv.notify_all();
        self.frames.wake_waiter();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn frame_pool_reuses_slots_when_unchanged_and_releases_on_clear() {
        let mut pool = FramePool::default();
        let mut scratch = Vec::new();
        let pixels = vec![42u8; 4 * 4 * 4];
        let (img1, scaled1) = pool.fill(4, 4, &pixels, None, None, &mut scratch);
        assert!(!scaled1);
        let ptr1 = pool.slots[0].as_ref().unwrap().as_bytes().as_ptr();
        let _held: Vec<_> = (1..FRAME_POOL_SLOTS)
            .map(|_| pool.fill(4, 4, &pixels, None, None, &mut scratch).0)
            .collect();
        assert!(pool.slots.iter().all(Option::is_some));
        drop(img1);
        let (_reused, _) = pool.fill(4, 4, &pixels, None, None, &mut scratch);
        let ptr_reused = pool.slots[0].as_ref().unwrap().as_bytes().as_ptr();
        assert_eq!(
            ptr1, ptr_reused,
            "slot 0 buffer allocation should be reused"
        );
        pool.clear();
        assert!(pool.is_empty());
    }

    #[test]
    fn frame_pool_scales_i420_to_bounds_and_drops_old_slots_on_switch() {
        let mut pool = FramePool::new();
        let mut scratch = Vec::new();
        let (w, h) = (1920u32, 1080u32);
        let chroma = (w / 2 * (h / 2)) as usize;
        let packed = vec![128u8; (w * h) as usize + 2 * chroma];
        let (y, uv) = packed.split_at((w * h) as usize);
        let (u, v) = uv.split_at(chroma);
        let pic = yapfast_core::picture::I420 {
            width: w,
            height: h,
            y,
            u,
            v,
            strides: [w, w / 2, w / 2],
            color: Default::default(),
        };

        let (full_img, full_scaled) = pool.fill(w, h, &packed, Some(pic), None, &mut scratch);
        assert!(!full_scaled);
        assert_eq!(
            (full_img.size().width, full_img.size().height),
            (1920, 1080)
        );
        assert!(pool.slots[0].is_some());

        // Switching to STRIP_BOUNDS drops the old 1080p slot immediately and scales.
        assert!(pool.bounds_changed(Some(STRIP_BOUNDS)));
        let (strip_img, strip_scaled) =
            pool.fill(w, h, &packed, Some(pic), Some(STRIP_BOUNDS), &mut scratch);
        assert!(strip_scaled);
        assert!(!pool.bounds_changed(Some(STRIP_BOUNDS)));
        assert_eq!(
            (strip_img.size().width, strip_img.size().height),
            yapfast_core::picture::fit(w, h, STRIP_BOUNDS)
        );
        assert!(pool.slots[0].is_some());
        assert!(pool.slots[1].is_none(), "old 1080p slot should be cleared");

        // PiP and multi-stream grid scale to their configured bounds.
        let (pip_img, pip_scaled) =
            pool.fill(w, h, &packed, Some(pic), Some(PIP_BOUNDS), &mut scratch);
        assert!(pip_scaled);
        assert_eq!(
            (pip_img.size().width, pip_img.size().height),
            yapfast_core::picture::fit(w, h, PIP_BOUNDS)
        );

        let (grid_img, grid_scaled) = pool.fill(
            w,
            h,
            &packed,
            Some(pic),
            Some(MULTI_GRID_BOUNDS),
            &mut scratch,
        );
        assert!(!grid_scaled, "1080p fits directly inside MULTI_GRID_BOUNDS");
        assert_eq!(
            (grid_img.size().width, grid_img.size().height),
            (1920, 1080)
        );

        // Legacy RGBA leaves size untouched even when bounds are supplied.
        let rgba = vec![7u8; 8 * 8 * 4];
        let (legacy_img, legacy_scaled) = pool.fill(8, 8, &rgba, None, Some((4, 4)), &mut scratch);
        assert!(!legacy_scaled);
        assert_eq!((legacy_img.size().width, legacy_img.size().height), (8, 8));
    }

    #[test]
    fn reports_at_once_after_a_quiet_spell_and_spaced_while_busy() {
        let last = Cell::new(None);
        assert_eq!(report_delay(&last), Duration::ZERO);
        let busy = report_delay(&last);
        assert!(busy > Duration::from_millis(40) && busy <= REPORT_SPACING);
        last.set(Some(Instant::now() - REPORT_SPACING));
        assert_eq!(report_delay(&last), Duration::ZERO);
    }

    #[test]
    fn sanitizes_attachment_filenames_against_traversal_and_windows_hazards() {
        assert_eq!(sanitize_attachment_filename("../../evil.png"), "evil.png");
        assert_eq!(
            sanitize_attachment_filename(r"a\b\note.txt:Zone.Identifier"),
            "note.txtZone.Identifier"
        );
        assert_eq!(sanitize_attachment_filename(".hidden.txt."), "hidden.txt");
        assert_eq!(sanitize_attachment_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_attachment_filename("lpt1"), "_lpt1");
        assert_eq!(sanitize_attachment_filename("..."), "attachment");
        assert_eq!(sanitize_attachment_filename("a\u{202e}b.png"), "ab.png");

        let long_ascii = format!("{}.png", "x".repeat(260));
        let clean_ascii = sanitize_attachment_filename(&long_ascii);
        assert!(clean_ascii.ends_with(".png"));
        assert!(clean_ascii.chars().count() <= 180);

        let long_cyrillic = format!("{}.tar", "ф".repeat(260));
        let clean_cyr = sanitize_attachment_filename(&long_cyrillic);
        assert!(clean_cyr.ends_with(".tar"));
        assert!(clean_cyr.chars().count() <= 180);
    }

    #[test]
    fn async_stream_converter_converts_off_thread_and_wakes_ui() {
        i_slint_backend_testing::init_no_event_loop();
        let frames = Arc::new(yapfast_core::frames::Frames::create(8, 4).unwrap());
        let mut writer = yapfast_core::frames::Writer::open(&frames.path().unwrap()).unwrap();
        frames.unlink();

        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_counter = wakes.clone();
        let converter = AsyncStreamConverter::start(
            frames.clone(),
            None,
            Arc::new(move || {
                wake_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
        );
        assert!(converter.same_frames(&frames));

        writer.write(8, 4, |buf| buf.fill(180)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut converted = None;
        while Instant::now() < deadline {
            if let Some(img) = converter.take_ready() {
                converted = Some(img);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let img = converted.expect("background converter should publish RGBA image");
        assert_eq!((img.size().width, img.size().height), (8, 4));
        assert!(wakes.load(std::sync::atomic::Ordering::Relaxed) >= 1);

        converter.update_target(Some(STRIP_BOUNDS), true);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut refreshed = None;
        while Instant::now() < deadline {
            if let Some(img) = converter.take_ready() {
                refreshed = Some(img);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(refreshed.is_some());

        // Pausing suppresses unnecessary conversions without destroying the converter;
        // resuming via `set_paused(false)` immediately republishes the current frame.
        converter.set_paused(true);
        std::thread::sleep(Duration::from_millis(15));
        let _ = converter.take_ready();
        let resume_started = Instant::now();
        converter.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut resumed = None;
        while Instant::now() < deadline {
            if let Some(img) = converter.take_ready() {
                resumed = Some(img);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            resumed.is_some(),
            "resuming converter should republish current frame"
        );
        assert!(
            resume_started.elapsed() < Duration::from_millis(200),
            "resuming converter must wake immediately without sleeping 250ms"
        );
        converter.stop_and_join();
    }

    #[test]
    fn paused_converter_does_not_spin_reclaims_once_and_resumes_all_paths() {
        i_slint_backend_testing::init_no_event_loop();
        assert_eq!(PAUSE_RECLAIM_GRACE, Duration::from_secs(2));

        let frames = Arc::new(yapfast_core::frames::Frames::create(16, 8).unwrap());
        let mut writer = yapfast_core::frames::Writer::open(&frames.path().unwrap()).unwrap();
        frames.unlink();

        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake_counter = wakes.clone();
        let converter = AsyncStreamConverter::start_with_grace(
            frames.clone(),
            None,
            Arc::new(move || {
                wake_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }),
            Duration::from_millis(60),
        );
        assert!(converter.is_alive());

        let wait_ready = |conv: &AsyncStreamConverter| -> Option<slint::Image> {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(img) = conv.take_ready() {
                    return Some(img);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            None
        };

        // 1. Publish a frame and start conversion.
        writer.write(16, 8, |buf| buf.fill(100)).unwrap();
        assert!(wait_ready(&converter).is_some());

        // 2. Pause while the producer continues writing frames.
        converter.set_paused(true);
        std::thread::sleep(Duration::from_millis(15));
        let _ = converter.take_ready();
        let wakes_while_paused_start = wakes.load(std::sync::atomic::Ordering::Relaxed);
        for step in 0..40u8 {
            writer.write(16, 8, |buf| buf.fill(120 + step)).unwrap();
            std::thread::sleep(Duration::from_millis(3));
        }

        // 3 & 4. Incoming frames cannot drive unbounded paused-loop iterations,
        // and cleanup runs once per pause interval after the grace deadline.
        let iters = converter
            .paused_loop_iters
            .load(std::sync::atomic::Ordering::Relaxed);
        let reclaims = converter
            .reclaim_count
            .load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            iters <= 10,
            "paused converter must sleep instead of spinning on incoming frames (iters={iters})"
        );
        assert_eq!(
            reclaims, 1,
            "paused cleanup must execute once per pause interval"
        );
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::Relaxed),
            wakes_while_paused_start,
            "paused converter must not publish frames to UI while paused"
        );
        assert!(
            converter.take_ready().is_none(),
            "ready buffer must be cleared after pause reclaim"
        );

        // 5 & 7. Resume through the real `update_target()` path and verify the
        // latest static picture becomes available without writing a new frame.
        let resume_started = Instant::now();
        converter.update_target(None, false);
        let resumed_via_target = wait_ready(&converter)
            .expect("update_target() resume must republish latest static frame");
        assert!(resume_started.elapsed() < Duration::from_millis(250));
        assert_eq!(
            (
                resumed_via_target.size().width,
                resumed_via_target.size().height
            ),
            (16, 8)
        );

        // 6. Pause again past deadline, then resume through `set_paused(false)`
        // without any new producer frame.
        converter.set_paused(true);
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(
            converter
                .reclaim_count
                .load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        converter.set_paused(false);
        assert!(
            wait_ready(&converter).is_some(),
            "set_paused(false) must republish latest static frame"
        );

        // 9. Rapid pause/resume cycles must remain responsive without lost wakeups.
        for _ in 0..20 {
            converter.set_paused(true);
            converter.set_paused(false);
        }
        converter.update_target(Some(STRIP_BOUNDS), true);
        assert!(wait_ready(&converter).is_some());

        // 8. Stop and join while paused must not hang.
        converter.set_paused(true);
        std::thread::sleep(Duration::from_millis(80));
        let stop_started = Instant::now();
        converter.stop_and_join();
        assert!(
            stop_started.elapsed() < Duration::from_millis(500),
            "stop_and_join while paused must exit promptly"
        );

        // 10. Drop while waiting (paused) exits cleanly without deadlock.
        let drop_conv = AsyncStreamConverter::start_with_grace(
            frames.clone(),
            None,
            Arc::new(|| {}),
            Duration::from_millis(20),
        );
        drop_conv.set_paused(true);
        std::thread::sleep(Duration::from_millis(40));
        let alive_flag = drop_conv.alive.clone();
        drop(drop_conv);
        let deadline = Instant::now() + Duration::from_secs(1);
        while alive_flag.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !alive_flag.load(std::sync::atomic::Ordering::Acquire),
            "dropped converter waiting in pause must exit promptly"
        );

        // 11. Replacing the source creates a new converter without leaking stale frames.
        let frames_b = Arc::new(yapfast_core::frames::Frames::create(12, 6).unwrap());
        let mut writer_b = yapfast_core::frames::Writer::open(&frames_b.path().unwrap()).unwrap();
        frames_b.unlink();
        let conv_a = AsyncStreamConverter::start(frames.clone(), None, Arc::new(|| {}));
        assert!(wait_ready(&conv_a).is_some());
        assert!(!conv_a.same_frames(&frames_b));
        let conv_b = AsyncStreamConverter::start(frames_b.clone(), None, Arc::new(|| {}));
        assert!(
            conv_b.take_ready().is_none(),
            "new converter for an empty replaced source must not yield stale frames"
        );
        writer_b.write(12, 6, |buf| buf.fill(220)).unwrap();
        let img_b = wait_ready(&conv_b).expect("new source must publish its own frame");
        assert_eq!((img_b.size().width, img_b.size().height), (12, 6));
        conv_a.stop_and_join();
        conv_b.stop_and_join();
    }
}
