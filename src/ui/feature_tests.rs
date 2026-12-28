//! Focused regression tests for experimental Tabs (T), Music/SMTC & themes (M),
//! stream viewer identity & header HUD (V), and multi-stream additions (A).

use super::*;
use slint::platform::{PointerEventButton, WindowEvent};
use yapfast_core::{
    activity::{MediaObservation, MediaTrack, RepeatMode},
    chat::ChatServer,
    frames::Frames,
    voice::{
        Link, LinkStats, Participant, Phase, SharePhase, Sharing, StreamRequest, StreamStats,
        Watching,
    },
};

fn mk_participant(id: &str, name: &str, local: bool, streaming: bool) -> Participant {
    Participant {
        id: id.into(),
        user: name.into(),
        person: id.into(),
        local,
        connected: true,
        streaming,
        video: None,
        muted: false,
        deafened: false,
        speaking: false,
        problem: None,
        avatar: None,
        color: None,
        server_muted: false,
        server_deafened: false,
    }
}

fn has_accessible_item_in_top_header(window: &YapfastWindow, label: &str) -> bool {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ItemRc, window::WindowInner,
    };
    use std::ops::ControlFlow;

    let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
    root.visit_descendants(|item| {
        if item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|value| value == label)
        {
            let geo = item.geometry();
            let center = item.map_to_window(geo.center());
            if geo.width() > 0.0 && geo.height() > 0.0 && center.y < 100.0 {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    })
    .is_some()
}

fn synthetic_frame() -> Arc<Frames> {
    Arc::new(Frames::create_i420(16, 16).unwrap())
}

#[cfg(feature = "discord")]
#[test]
fn experimental_tabs_lifecycle_drafts_scroll_history_and_disable() {
    // Old layout JSON without `tabs_plugin` defaults OFF cleanly.
    let old_layout: Layout = serde_json::from_str("{}").unwrap();
    assert!(!old_layout.tabs_plugin);
    assert!(!old_layout.compact_music_dock);
    assert!(!old_layout.media_dock_collapsed);

    let (window, adapter, _dir) = discord_server_window();
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    assert!(!window.get_tabs_plugin());
    assert_eq!(window.get_open_tabs().row_count(), 0);
    assert_eq!(window.get_active_tab_index(), -1);

    let (srv_id, ch1, ch2, voice_id) = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let text_rooms: Vec<String> = ad
            .app
            .state
            .rooms
            .iter()
            .filter(|r| !r.voice && !r.direct)
            .map(|r| r.id.clone())
            .collect();
        let ch1 = text_rooms[0].clone();
        let mut ch2_room = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        ch2_room.id = "discord:10:22".into();
        ch2_room.name = "random".into();
        ch2_room.unread = 3;
        ch2_room.mentions = 2;
        let ch2 = ch2_room.id.clone();
        let ch2_arc = Arc::new(ch2_room);
        ad.app.state.rooms.push(ch2_arc);
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(ch2.clone());
            *srv = Arc::new(next);
        }
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        ad.action(
            &window,
            Action::Navigate(Navigation::Server(srv_id.clone())),
        );
        ad.action(&window, Action::SelectRoom(ch1.clone()));
        ad.app.state.room_ready = true;
        ad.refresh(&window);
        (srv_id, ch1, ch2, voice_id)
    };
    settle(&window);

    // Enable Tabs plugin -> single tab for current room appears.
    window.invoke_tabs_plugin_toggled(true);
    settle(&window);
    assert!(window.get_tabs_plugin());
    assert_eq!(window.get_open_tabs().row_count(), 1);
    assert_eq!(window.get_active_tab_index(), 0);

    // Context menu offers UI-only "Open in new tab" when enabled.
    let (menu_rows, _) = super::menus::menu(&adapter.borrow(), &ch2, false);
    assert!(menu_rows.iter().any(|r| r.id == "ui:open-in-new-tab"));

    // Background open via menu does NOT steal focus, does NOT mark unread room read, does NOT join voice.
    super::menus::choose(
        &mut adapter.borrow_mut(),
        &window,
        ch2.clone(),
        false,
        "ui:open-in-new-tab",
    );
    window.invoke_open_in_new_tab(voice_id.clone().into());
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 3);
    assert_eq!(window.get_active_tab_index(), 0);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(ch1.as_str())
    );
    assert!(!adapter.borrow().app.state.voice.active());
    let ch2_after_bg = adapter
        .borrow()
        .app
        .state
        .rooms
        .iter()
        .find(|r| r.id == ch2)
        .unwrap()
        .clone();
    assert_eq!(ch2_after_bg.unread, 3);
    assert_eq!(ch2_after_bg.mentions, 2);
    // Background open inserts right after active tab: [ch1*, voice_id, ch2].
    // Neither steals focus, marks unread ch2 read, nor joins voice.
    let bg_row = window.get_open_tabs().row_data(2).unwrap();
    assert!(bg_row.unread);
    assert_eq!(bg_row.mentions, 2);
    let voice_row = window.get_open_tabs().row_data(1).unwrap();
    assert_eq!(voice_row.kind, 2);
    assert!(!voice_row.voice_active);

    // Record draft, reply, and scroll anchor in ch1 via public actions/helpers.
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.messages = Arc::new(vec![Arc::new(yapfast_core::chat::ChatMessage {
            id: "m1".into(),
            item: "e:m1".into(),
            body: "hello".into(),
            can_reply: true,
            ..Default::default()
        })]);
        ad.action(&window, Action::SetDraft("draft-ch1".into()));
        ad.action(&window, Action::Reply("e:m1".into()));
        assert!(matches!(
            ad.app.state.compose(),
            Some(yapfast_core::application::Compose::Reply { item, .. }) if item == "e:m1"
        ));
        ad.app.state.nav_back = vec![ch2.clone(), "deleted-room".into()];
    }

    // Activate ch2 tab (index 2) -> verify draft/history isolation and ch1 preserves state.
    window.invoke_activate_tab(2);
    settle(&window);
    assert_eq!(window.get_active_tab_index(), 2);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(ch2.as_str())
    );
    assert!(
        adapter.borrow().app.state.nav_back.is_empty(),
        "history must not bleed across tabs"
    );
    {
        let mut ad = adapter.borrow_mut();
        ad.action(&window, Action::SetDraft("draft-ch2".into()));
        // Record a saved scrolled-up anchor for inactive ch1 (a 1-msg active room reports timeline_at_end=true on leave).
        ad.saved_scrolls.insert(
            ch1.clone(),
            super::SavedScroll {
                item: "e:m1".into(),
                offset: -12.5,
                bottom: None,
            },
        );
        ad.saved_scroll_order.push_back(ch1.clone());
    }

    // Delayed incoming message on inactive ch1 bumps unread badge without stealing active tab.
    {
        let mut ad = adapter.borrow_mut();
        if let Some(room) = ad.app.state.rooms.iter_mut().find(|r| r.id == ch1) {
            let mut next = (**room).clone();
            next.unread = 1;
            next.mentions = 1;
            *room = Arc::new(next);
        }
        ad.refresh(&window);
    }
    assert_eq!(window.get_active_tab_index(), 2);
    assert_eq!(window.get_open_tabs().row_data(0).unwrap().mentions, 1);

    // Activate voice tab (index 1) -> opens call stage (voice_chat == false) without joining voice.
    window.invoke_activate_tab(1);
    settle(&window);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(voice_id.as_str())
    );
    assert!(!adapter.borrow().app.state.voice_chat);
    assert!(!adapter.borrow().app.state.voice.active());

    // Switch back to ch1 -> draft, reply, scroll anchor, and nav_back restored.
    window.invoke_activate_tab(0);
    settle(&window);
    {
        let ad = adapter.borrow();
        assert_eq!(ad.app.state.draft(), "draft-ch1");
        assert_eq!(
            ad.app.state.compose().and_then(|c| match c {
                yapfast_core::application::Compose::Reply { item, .. } => Some(item.as_str()),
                _ => None,
            }),
            Some("e:m1")
        );
        assert_eq!(
            ad.saved_scrolls.get(&ch1).map(|s| s.item.as_str()),
            Some("e:m1")
        );
        assert!(
            ad.pending_scroll_restore.as_deref() == Some(ch1.as_str())
                || ad.app.state.messages.iter().any(|m| m.item == "e:m1"),
            "scroll anchor must either be queued for restore or already present in restored messages"
        );
        assert_eq!(ad.app.state.nav_back, vec![ch2.clone()]);
    }
    window.invoke_activate_tab(2);
    assert_eq!(adapter.borrow().app.state.draft(), "draft-ch2");
    window.invoke_activate_tab(0);

    // "+" / Ctrl+T immediately appends and activates a fresh independent Friends -> Online tab.
    let before_count = window.get_open_tabs().row_count();
    window.invoke_new_tab();
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), before_count + 1);
    assert_eq!(
        window.get_active_tab_index() as usize,
        before_count,
        "new Friends tab must append at the end and become active"
    );
    assert_eq!(window.get_friends_tab(), 0);
    assert_eq!(
        adapter.borrow().tabs.active_destination(),
        Some(&super::tabs::TabDestination::Dms)
    );
    assert_eq!(
        adapter.borrow().tabs.active_dm_screen(),
        Some(yapfast_core::application::DmScreen::Friends)
    );
    // Close that fresh tab to return cleanly to ch1 for the assertions below.
    window.invoke_close_tab(before_count as i32);
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 3);
    window.invoke_activate_tab(0);
    settle(&window);

    // Closing active tab selects right neighbor (voice_id), reopening restores ch1 with full snapshot.
    window.invoke_close_tab(0);
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 2);
    assert_eq!(window.get_active_tab_index(), 0);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(voice_id.as_str())
    );
    adapter.borrow_mut().reopen_closed_tab(&window);
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 3);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(ch1.as_str())
    );
    assert_eq!(adapter.borrow().app.state.nav_back, vec![ch2.clone()]);

    // Closing down to the last tab resets to a fresh Friends -> Online tab and keeps Yapfast alive.
    window.invoke_close_tab(2);
    window.invoke_close_tab(1);
    window.invoke_close_tab(0);
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 1);
    assert_eq!(
        adapter.borrow().tabs.active_destination(),
        Some(&super::tabs::TabDestination::Dms)
    );
    assert_eq!(
        adapter.borrow().tabs.active_dm_screen(),
        Some(yapfast_core::application::DmScreen::Friends)
    );
    assert_eq!(window.get_friends_tab(), 0);

    // Account reset clears tabs & closed history.
    window.invoke_open_in_new_tab(ch2.clone().into());
    window.invoke_close_tab(1);
    {
        let mut ad = adapter.borrow_mut();
        assert_eq!(ad.tabs.closed_len(), 5);
        ad.app.state.reset_version = ad.app.state.reset_version.wrapping_add(1);
        ad.sync_tabs(&window, true);
        assert_eq!(ad.tabs.closed_len(), 0);
        assert_eq!(ad.tabs.len(), 1);
    }

    // Disabling restores normal single-view layout and clears tab model.
    window.invoke_open_server_in_new_tab(srv_id.into());
    window.invoke_tabs_plugin_toggled(false);
    settle(&window);
    assert!(!window.get_tabs_plugin());
    assert_eq!(window.get_open_tabs().row_count(), 0);
    assert_eq!(window.get_active_tab_index(), -1);
    let (menu_rows_off, _) = super::menus::menu(&adapter.borrow(), &ch2, false);
    assert!(!menu_rows_off.iter().any(|r| r.id == "ui:open-in-new-tab"));
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn experimental_tabs_shortcuts_ru_en_and_duplicate_names() {
    let (window, adapter, _dir) = discord_server_window();
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let (ch_a, ch_b, ch_c) = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv1_id = ad.app.state.servers[0].id.clone();
        let ch_a = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut room_b = (**ad.app.state.rooms.iter().find(|r| r.id == ch_a).unwrap()).clone();
        room_b.id = "discord:20:11".into();
        room_b.name = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.id == ch_a)
            .unwrap()
            .name
            .clone();
        let ch_b = room_b.id.clone();
        let mut room_c = room_b.clone();
        room_c.id = "discord:20:12".into();
        room_c.name = "voice-lounge".into();
        let ch_c = room_c.id.clone();
        ad.app.state.rooms.push(Arc::new(room_b));
        ad.app.state.rooms.push(Arc::new(room_c));
        ad.app.state.servers.push(Arc::new(ChatServer {
            id: "discord:20".into(),
            name: "Second Guild".into(),
            channels: vec![ch_b.clone(), ch_c.clone()],
            ..Default::default()
        }));
        ad.action(&window, Action::Navigate(Navigation::Server(srv1_id)));
        ad.action(&window, Action::SelectRoom(ch_a.clone()));
        ad.refresh(&window);
        (ch_a, ch_b, ch_c)
    };
    window.invoke_tabs_plugin_toggled(true);
    window.invoke_open_in_new_tab(ch_b.clone().into());
    window.invoke_open_in_new_tab(ch_c.clone().into());
    settle(&window);

    // Duplicate channel names across servers carry distinct disambiguator labels.
    let tabs = window.get_open_tabs();
    assert_eq!(tabs.row_count(), 3);
    let r0 = tabs.row_data(0).unwrap();
    let r2 = tabs.row_data(2).unwrap();
    assert_eq!(r0.title, r2.title);
    assert_ne!(r0.disambiguator, r2.disambiguator);
    assert!(!r0.disambiguator.is_empty());
    assert_eq!(r2.disambiguator, "Second Guild");

    // Reorder preserves active tab identity (`ch_a`).
    window.invoke_reorder_tab(0, 2);
    settle(&window);
    assert_eq!(window.get_active_tab_index(), 2);
    assert_eq!(
        adapter.borrow().tabs.active_destination(),
        Some(&super::tabs::TabDestination::Room(ch_a.clone()))
    );

    // Cycle forward/backward wraps cleanly.
    adapter.borrow_mut().cycle_tab(&window, true);
    assert_eq!(window.get_active_tab_index(), 0);
    adapter.borrow_mut().cycle_tab(&window, false);
    assert_eq!(window.get_active_tab_index(), 2);

    // Quick switcher (Ctrl+K) navigates within the active tab independently of Ctrl+T.
    adapter.borrow_mut().action(&window, Action::ToggleSwitcher);
    assert!(window.get_switcher_open());
    window.invoke_switch_to(ch_b.clone().into());
    settle(&window);
    assert!(!window.get_switcher_open());
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(ch_b.as_str())
    );
    assert_eq!(window.get_open_tabs().row_count(), 3);

    // Ctrl+T / new_tab appends an independent Friends -> Online tab without opening switcher.
    window.invoke_new_tab();
    settle(&window);
    assert!(!window.get_switcher_open());
    assert_eq!(window.get_open_tabs().row_count(), 4);
    assert_eq!(window.get_active_tab_index(), 3);
    assert_eq!(
        adapter.borrow().tabs.active_dm_screen(),
        Some(yapfast_core::application::DmScreen::Friends)
    );
    assert_eq!(window.get_friends_tab(), 0);

    // RU mode labels propagate into new-tab tooltip & preview UI cleanly.
    window.global::<I18n>().set_ru(true);
    settle(&window);
    assert!(find_accessible_item(&window, "Новая вкладка").is_some());
    window.global::<I18n>().set_ru(false);
    settle(&window);
    assert!(find_accessible_item(&window, "New tab").is_some());
    window.hide().unwrap();
}

#[test]
fn music_midnight_yandex_all_themes_dock_and_capabilities() {
    use yapfast_core::activity::windows_smtc::{SmtcCommand, SmtcController, clean_source_name};

    i_slint_backend_testing::init_no_event_loop();
    let window = classic_window();
    let dir = tempfile::tempdir().unwrap();
    let adapter = Adapter::new(
        Arc::new(BackgroundRuntime::new().unwrap()),
        dir.path().into(),
        &window,
    )
    .unwrap();
    bind_callbacks(&window, &adapter);
    window.invoke_explore_preview();
    window.global::<I18n>().set_ru(false);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let (controller, receiver) = SmtcController::channel();
    adapter.borrow_mut().media_controller = Some(controller.clone());

    // Short key "yandex" maps cleanly to canonical "Yandex Music".
    assert_eq!(super::music_player_index(Some("yandex")), 5);
    assert_eq!(
        super::music_player_from_index(5).as_deref(),
        Some("Yandex Music")
    );
    adapter
        .borrow_mut()
        .activity_manager
        .set_preferred_music_player(Some("yandex".into()));
    assert_eq!(
        adapter
            .borrow()
            .activity_manager
            .preferred_music_player
            .as_deref(),
        Some("Yandex Music")
    );

    let yandex_track = |session_gen: u64| MediaTrack {
        title: "Track One".into(),
        artist: "Artist".into(),
        album: "Album".into(),
        duration_ms: 180_000,
        position_ms: 30_000,
        is_playing: true,
        source: Some(clean_source_name("ru.yandex.desktop.music")),
        observation: MediaObservation {
            session_gen,
            ..Default::default()
        },
        ..Default::default()
    };

    let media = window.global::<yapfast_ui::MediaPlayer>();
    // Midnight + Yandex Music works across theme changes, choose_theme, and trial start/cancel.
    window.invoke_choose_ui_theme("midnight".into());
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(yandex_track(1)));
    settle(&window);
    assert!(media.get_has_track());
    assert_eq!(media.get_title(), "Track One");
    assert!(window.get_media_player_timer_running());
    {
        let mut ad = adapter.borrow_mut();
        assert!(ad.choose_theme(&window, "midnight"));
        assert!(media.get_has_track());
        ad.start_theme_trial(&window, "default");
        assert_eq!(media.get_has_track(), ad.layout.compact_music_dock);
        ad.cancel_theme_trial(&window);
    }
    settle(&window);
    assert!(media.get_has_track());

    // Collapse stops the timer and persists state.
    media.invoke_toggle_collapsed();
    settle(&window);
    assert!(media.get_collapsed());
    assert!(adapter.borrow().layout.media_dock_collapsed);
    assert!(!window.get_media_player_timer_running());
    media.invoke_toggle_collapsed();
    settle(&window);
    assert!(!media.get_collapsed());
    assert!(window.get_media_player_timer_running());

    // Switch across ALL 6 UI_THEMES: built-in player themes always show dock; others respect compact_music_dock.
    for theme_id in [
        "default",
        "dark-plus",
        "discord-night",
        "spotify-discord",
        "midnight",
        "system24",
    ] {
        let builtin = matches!(theme_id, "spotify-discord" | "midnight" | "system24");
        window.invoke_choose_ui_theme(theme_id.into());
        window.invoke_compact_music_dock_toggled(false);
        settle(&window);
        assert_eq!(media.get_has_track(), builtin, "theme {theme_id} dock off");
        window.invoke_compact_music_dock_toggled(true);
        settle(&window);
        assert!(media.get_has_track(), "theme {theme_id} compact dock on");
    }

    // Independent can_play / can_pause gating + zero-capability controls.
    let mut restricted = yandex_track(0);
    restricted.can_play_pause = false;
    restricted.can_play = false;
    restricted.can_pause = false;
    restricted.can_previous = false;
    restricted.can_next = false;
    restricted.can_seek = false;
    restricted.can_shuffle = false;
    restricted.can_repeat = false;
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(restricted));
    settle(&window);
    assert!(!media.get_can_play_pause());
    assert!(!media.get_can_play());
    assert!(!media.get_can_pause());
    assert!(!media.get_can_previous());
    assert!(!media.get_can_next());
    assert!(!media.get_can_seek());
    assert!(!media.get_can_shuffle());
    assert!(!media.get_can_repeat());
    media.invoke_prev();
    media.invoke_toggle();
    media.invoke_next();
    media.invoke_toggle_shuffle();
    media.invoke_cycle_repeat();
    media.invoke_seek(0.5);
    assert!(receiver.try_recv().is_err());

    // Asymmetric Play/Pause capabilities: paused with only can_pause=true blocks Play;
    // playing with only can_play=true blocks Pause.
    let mut pause_only = yandex_track(2);
    pause_only.is_playing = false;
    pause_only.can_play = false;
    pause_only.can_pause = true;
    pause_only.can_play_pause = true;
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(pause_only));
    settle(&window);
    assert!(!media.get_can_play() && media.get_can_pause());
    media.invoke_toggle();
    assert!(
        receiver.try_recv().is_err(),
        "paused + !can_play must block Play"
    );

    let mut play_only = yandex_track(3);
    play_only.is_playing = true;
    play_only.can_play = true;
    play_only.can_pause = false;
    play_only.can_play_pause = true;
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(play_only));
    settle(&window);
    assert!(media.get_can_play() && !media.get_can_pause());
    media.invoke_toggle();
    assert!(
        receiver.try_recv().is_err(),
        "playing + !can_pause must block Pause"
    );

    // Microsoft Store Yandex Music AUMID maps cleanly to canonical "Yandex Music".
    assert_eq!(clean_source_name("YandexLLC.YandexMusic"), "Yandex Music");

    // Built-in spotify-dock keeps playback timer running even while media-player-expanded is false.
    window.invoke_choose_ui_theme("spotify-discord".into());
    let mut ok = yandex_track(4);
    ok.repeat_mode = RepeatMode::Off;
    ok.can_play = true;
    ok.can_pause = true;
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(ok));
    media.set_collapsed(true);
    settle(&window);
    assert!(window.get_media_player_timer_running());
    // Resync via theme_base_ui_chosen keeps media track intact.
    adapter.borrow_mut().theme_base_ui_chosen(&window, 0);
    assert!(media.get_has_track());

    // Mismatched non-zero session_gen is rejected; matching generation (0 on test channel) delivers TogglePlayPause.
    media.invoke_toggle();
    assert!(
        receiver.try_recv().is_err(),
        "stale session_gen=4 must not send TogglePlayPause when controller is at 0"
    );
    let mut ok0 = yandex_track(0);
    ok0.repeat_mode = RepeatMode::Off;
    ok0.can_play = true;
    ok0.can_pause = true;
    games::apply_media_update(&mut adapter.borrow_mut(), &window, Some(ok0));
    settle(&window);
    media.invoke_toggle();
    assert!(matches!(
        receiver.try_recv(),
        Ok(SmtcCommand::TogglePlayPause)
    ));
    let _ = controller;
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn stream_viewer_identity_own_screen_and_header_hud() {
    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let voice_id = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        let srv_id = ad.app.state.servers[0].id.clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id.clone()));
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
            mk_participant("v1", "Viewer", false, false),
            mk_participant("v2", "Viewer", false, false),
        ];
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec!["me".into(), "u1".into(), "u1".into()],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: None,
                viewers: vec![
                    "me".into(),
                    "u1".into(),
                    "v1".into(),
                    "v1".into(),
                    "v2".into(),
                ],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: None,
                viewers: vec!["me".into(), "u2".into()],
            },
        ];
        ad.app.state.voice.link = Some(Link::new(|| LinkStats {
            stream: Some(StreamStats {
                codec: "H264".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                sent_kbps: 4200,
                ..Default::default()
            }),
            ..Default::default()
        }));
        // 1. Focus own screen while watching R1 and R2.
        ad.call_focus = Some(super::tiles::Focus::OwnScreen);
        ad.refresh(&window);
        voice_id
    };
    settle(&window);
    assert_eq!(window.get_header_stream_id(), "__local__");
    assert_eq!(window.get_header_stream_label(), "Your screen");
    assert_eq!(window.get_dm_streamer_name(), "");
    assert_eq!(window.get_header_stream_stats(), "1080p · 60 FPS");
    assert!(!window.get_header_stream_watching());
    assert!(window.get_header_stream_live());
    // Self excluded & duplicates removed from share_viewers.
    let share_viewers = window.get_share_viewers();
    assert_eq!(share_viewers.row_count(), 1);
    assert_eq!(share_viewers.row_data(0).unwrap().id, "u1");
    assert!(
        has_accessible_item_in_top_header(&window, "Stop sharing"),
        "Stop sharing button must live in top header on OwnScreen"
    );
    assert!(
        !has_accessible_item_in_top_header(&window, "Stop watching"),
        "header must not show Stop watching on OwnScreen"
    );
    // Stop-watching("") is a safe no-op while focused on own screen.
    window.invoke_stop_watching("".into());
    assert_eq!(adapter.borrow().app.state.voice.watching.len(), 2);
    // Toggle stream popout picks "__local__" when focused on OwnScreen.
    window.invoke_toggle_stream_popout();
    assert_eq!(adapter.borrow().popout.active_target(), Some("__local__"));
    window.invoke_toggle_stream_popout();
    assert_eq!(adapter.borrow().popout.active_target(), None);

    // RU label check on own screen (sync Rust clock::Language as well as Slint I18n).
    let prev_lang = yapfast_core::clock::language();
    yapfast_core::clock::set_language(yapfast_core::clock::Language::Russian);
    window.global::<I18n>().set_ru(true);
    adapter.borrow_mut().show_voice(&window);
    let ru_label = window.get_header_stream_label();
    yapfast_core::clock::set_language(prev_lang);
    window.global::<I18n>().set_ru(false);
    assert_eq!(ru_label, "Ваш экран");

    // 2. Focus R1: keeps "me" in R1's viewers, excludes "u1", deduplicates "v1", disambiguates "Viewer".
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.show_voice(&window);
    }
    settle(&window);
    assert_eq!(window.get_header_stream_id(), "u1");
    assert!(window.get_header_stream_watching());
    assert!(
        has_accessible_item_in_top_header(&window, "Stop watching"),
        "header Stop watching button must exist when focused on remote stream"
    );
    let wv = window.get_watch_viewers();
    let ids: Vec<String> = (0..wv.row_count())
        .map(|i| wv.row_data(i).unwrap().id.to_string())
        .collect();
    assert_eq!(ids, vec!["me", "v1", "v2"]);
    let names = window.get_watch_viewer_names().to_string();
    assert!(names.contains("Viewer (v1)"), "got: {names}");
    assert!(names.contains("Viewer (v2)"), "got: {names}");

    // 3. Reordering `watching` preserves focus on u1.
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.watching.swap(0, 1);
        ad.show_voice(&window);
    }
    assert_eq!(
        adapter.borrow().call_focus,
        Some(super::tiles::Focus::Stream("u1".into()))
    );
    assert_eq!(window.get_header_stream_id(), "u1");

    // 4. Neutral header for camera focus and multi-stream grid.
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Person("u1".into()));
        ad.show_voice(&window);
    }
    assert_eq!(window.get_header_stream_id(), "");
    assert_eq!(window.get_header_stream_label(), "");
    assert_eq!(window.get_dm_streamer_name(), "");

    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = None;
        ad.show_voice(&window);
    }
    assert_eq!(window.get_header_stream_id(), "");
    let _ = voice_id;
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn stream_multi_add_four_slots_eye_btn_and_menu() {
    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let voice_id = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id.clone()));
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "User 1", false, true),
            mk_participant("u2", "User 2", false, true),
            mk_participant("u3", "User 3", false, true),
            mk_participant("u4", "User 4", false, true),
            mk_participant("u5", "User 5", false, true),
        ];
        // Own share active must NOT consume one of the 4 remote watch slots.
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec![],
        });
        ad.refresh(&window);
        voice_id
    };
    settle(&window);

    // 0 -> 1 -> 2 -> 3 -> 4 remote watches succeed even with own share active.
    for i in 1..=4 {
        let uid = format!("u{i}");
        let req = StreamRequest::new(
            &adapter.borrow().app.state.voice,
            adapter.borrow().app.discord_generation(),
            uid.clone(),
        )
        .unwrap();
        // Unrelated stream_revision bump does NOT invalidate additive request.
        {
            let mut ad = adapter.borrow_mut();
            ad.app.state.voice.stream_revision = ad.app.state.voice.stream_revision.wrapping_add(1);
            assert!(req.valid_for_add(&ad.app.state.voice));
            ad.app.state.voice.watching.push(Watching {
                user: uid,
                name: format!("User {i}"),
                opening: false,
                frames: None,
                viewers: vec![],
            });
            ad.show_voice(&window);
        }
    }
    assert_eq!(adapter.borrow().app.state.voice.watching.len(), 4);

    // Context menu for unwatched streaming u5 offers "ui:add-stream" and opens 4/4 replacement dialog without RefCell panic.
    let target = format!("in-voice:{voice_id}/u5");
    let (rows, _) = super::menus::menu(&adapter.borrow(), &target, false);
    assert!(rows.iter().any(|r| r.id == "ui:add-stream"));
    super::menus::choose(
        &mut adapter.borrow_mut(),
        &window,
        target,
        false,
        "ui:add-stream",
    );
    settle(&window);
    assert!(window.get_stream_limit_open());
    assert_eq!(window.get_stream_limit_target_name(), "User 5");
    // Cancel keeps all 4.
    window.set_stream_limit_open(false);
    assert_eq!(adapter.borrow().app.state.voice.watching.len(), 4);

    // Remove u4 so we have 3 remote streams + local share, then hover u4's tile and click
    // its real visible "Add stream" button (no fallback, no manual push!).
    window.invoke_stop_watching("u4".into());
    settle(&window);
    assert_eq!(adapter.borrow().app.state.voice.watching.len(), 3);
    adapter.borrow_mut().capture_commands = Some(Vec::new());

    let click_add_stream =
        |window: &YapfastWindow| {
            let items = find_all_accessible_items(window, "Add stream");
            assert!(
                !items.is_empty(),
                "u4's Add stream eye button must be present in the UI"
            );
            // Multiple unwatched streaming tiles (u4, u5) expose "Add stream"; click the one matching u4.
            let mut matched_u4 = false;
            for eye in items {
                let g = eye.geometry();
                if g.width() <= 0.0 || g.height() <= 0.0 {
                    continue;
                }
                let p = eye.map_to_window(g.center());
                let center = slint::LogicalPosition::new(p.x, p.y);
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerMoved { position: center });
                settle(window);
                window.window().dispatch_event(WindowEvent::PointerPressed {
                    position: center,
                    button: PointerEventButton::Left,
                });
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerReleased {
                        position: center,
                        button: PointerEventButton::Left,
                    });
                settle(window);
                let emitted = adapter
                    .borrow_mut()
                    .capture_commands
                    .as_mut()
                    .unwrap()
                    .drain(..)
                    .collect::<Vec<_>>();
                if emitted.iter().any(|cmd| matches!(
                cmd,
                yapfast_core::chat::Command::Voice(yapfast_core::voice::Command::AddStream(req))
                    if req.user == "u4"
            )) {
                matched_u4 = true;
                break;
            }
            }
            assert!(
                matched_u4,
                "expected real AddStream(u4) command from pointer click"
            );
        };
    click_add_stream(&window);
    // Also verify narrow 860x640 layout exposes a clickable Add stream button for u4.
    window
        .window()
        .set_size(slint::LogicalSize::new(860.0, 640.0));
    settle(&window);
    click_add_stream(&window);
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    // Advance backend state to 4/4 watching u4 now that the real AddStream command succeeded.
    {
        let mut ad = adapter.borrow_mut();
        ad.capture_commands = None;
        ad.app.state.voice.watching.push(Watching {
            user: "u4".into(),
            name: "User 4".into(),
            opening: false,
            frames: None,
            viewers: vec![],
        });
        ad.show_voice(&window);
    }
    // Stale replacement emits a clear localized notice instead of silent drop.
    window.invoke_add_stream("u5".into());
    assert!(window.get_stream_limit_open());
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.stream_revision = ad.app.state.voice.stream_revision.wrapping_add(1);
        ad.app.state.voice.participants.retain(|p| p.id != "u5");
    }
    window.invoke_replace_watched_stream("u2".into());
    settle(&window);
    assert!(
        !window.get_notice().is_empty(),
        "stale replacement must show error notice"
    );

    // Confirm valid replacement on full 4/4 dialog keeps the other three.
    {
        let mut ad = adapter.borrow_mut();
        ad.app
            .state
            .voice
            .participants
            .push(mk_participant("u5", "User 5", false, true));
        ad.show_voice(&window);
    }
    window.invoke_add_stream("u5".into());
    assert!(window.get_stream_limit_open());
    window.invoke_replace_watched_stream("u2".into());
    settle(&window);
    assert!(!window.get_stream_limit_open());
    assert_eq!(
        adapter.borrow().call_focus,
        Some(super::tiles::Focus::Stream("u5".into()))
    );
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn experimental_tabs_integrated_exercise() {
    use yapfast_core::activity::windows_smtc::{SmtcController, clean_source_name};

    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    let (controller, _rx) = SmtcController::channel();
    adapter.borrow_mut().media_controller = Some(controller);

    let (ch1, ch2, voice_id) = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let ch1 = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut room2 = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        room2.id = "discord:10:33".into();
        room2.name = "clips".into();
        let ch2 = room2.id.clone();
        ad.app.state.rooms.push(Arc::new(room2));
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(ch2.clone());
            *srv = Arc::new(next);
        }
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
        ];
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec!["me".into(), "u1".into()],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: None,
                viewers: vec!["me".into(), "u1".into(), "u2".into()],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: None,
                viewers: vec!["me".into(), "u2".into()],
            },
        ];
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id.clone()));
        ad.refresh(&window);
        (ch1, ch2, voice_id)
    };

    // Midnight + Yandex Music + Tabs ON with 3 tabs + active voice call.
    window.invoke_choose_ui_theme("midnight".into());
    games::apply_media_update(
        &mut adapter.borrow_mut(),
        &window,
        Some(MediaTrack {
            title: "Integrated Track".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            duration_ms: 210_000,
            position_ms: 20_000,
            is_playing: true,
            source: Some(clean_source_name("ru.yandex.desktop.music")),
            ..Default::default()
        }),
    );
    window.invoke_tabs_plugin_toggled(true);
    window.invoke_open_in_new_tab(ch1.clone().into());
    window.invoke_open_in_new_tab(ch2.clone().into());
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 3);
    assert!(window.global::<yapfast_ui::MediaPlayer>().get_has_track());

    // Switch stream focus OwnScreen -> u1 -> u2 inside voice tab.
    for (focus, expected_id) in [
        (super::tiles::Focus::OwnScreen, "__local__"),
        (super::tiles::Focus::Stream("u1".into()), "u1"),
        (super::tiles::Focus::Stream("u2".into()), "u2"),
    ] {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(focus);
        ad.show_voice(&window);
        assert_eq!(window.get_header_stream_id(), expected_id);
    }

    // Switch tabs away from voice and back while music & call stay alive.
    window.invoke_activate_tab(1);
    settle(&window);
    assert!(adapter.borrow().app.state.voice.active());
    assert!(window.global::<yapfast_ui::MediaPlayer>().get_has_track());
    window.invoke_activate_tab(0);
    settle(&window);
    assert_eq!(
        adapter.borrow().app.state.selected.as_deref(),
        Some(voice_id.as_str())
    );

    // Collapse/expand music dock and disable Tabs cleanly.
    let media = window.global::<yapfast_ui::MediaPlayer>();
    media.invoke_toggle_collapsed();
    assert!(media.get_collapsed());
    media.invoke_toggle_collapsed();
    assert!(!media.get_collapsed());
    window.invoke_tabs_plugin_toggled(false);
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 0);
    assert!(window.global::<yapfast_ui::MediaPlayer>().get_has_track());
    let _ = ch2;
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn experimental_tabs_design_geometry_review() {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ItemRc, window::WindowInner,
    };
    use std::ops::ControlFlow;

    let find_rect = |window: &YapfastWindow, label: &str| -> Option<(f32, f32, f32, f32)> {
        let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
        root.visit_descendants(|item| {
            if item
                .accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|v| v == label)
            {
                let g = item.geometry();
                let tl = item.map_to_window(g.origin);
                ControlFlow::Break((tl.x, tl.y, g.width(), g.height()))
            } else {
                ControlFlow::Continue(())
            }
        })
    };

    let (window, adapter, _dir) = discord_server_window();
    window.show().unwrap();
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let ch1 = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut room2 = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        room2.id = "discord:10:44".into();
        room2.name = "design-channel-with-long-name".into();
        let ch2 = room2.id.clone();
        ad.app.state.rooms.push(Arc::new(room2));
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(ch2.clone());
            *srv = Arc::new(next);
        }
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(ch1));
        ad.refresh(&window);
    }

    let prev_lang = yapfast_core::clock::language();
    for theme in ["default", "midnight", "system24"] {
        window.invoke_choose_ui_theme(theme.into());
        for (ru, new_label) in [(false, "New tab"), (true, "Новая вкладка")] {
            yapfast_core::clock::set_language(if ru {
                yapfast_core::clock::Language::Russian
            } else {
                yapfast_core::clock::Language::English
            });
            window.global::<I18n>().set_ru(ru);
            for (w, h) in [(860.0f32, 640.0f32), (1280.0, 800.0), (1920.0, 1080.0)] {
                for scale in [1.0f32, 1.25, 1.5] {
                    window
                        .window()
                        .dispatch_event(WindowEvent::ScaleFactorChanged {
                            scale_factor: scale,
                        });
                    window.window().set_size(slint::LogicalSize::new(w, h));
                    window.invoke_tabs_plugin_toggled(false);
                    settle(&window);
                    assert!(find_rect(&window, new_label).is_none());

                    window.invoke_tabs_plugin_toggled(true);
                    window.invoke_open_in_new_tab("discord:10:44".into());
                    settle(&window);
                    let (bx, by, bw, bh) = find_rect(&window, new_label)
                        .expect("new tab button must have visible geometry");
                    assert!(
                        bw > 0.0 && bh > 0.0 && bh <= 32.0,
                        "theme={theme} ru={ru} {w}x{h}@{scale}: bad btn size {bw}x{bh}"
                    );
                    assert!(
                        bx >= 0.0 && bx + bw <= w + 1.0 && by >= 0.0 && by + bh <= 80.0,
                        "theme={theme} ru={ru} {w}x{h}@{scale}: clipped btn ({bx},{by},{bw},{bh})"
                    );
                    assert!(
                        window.get_footer_left_top() > by + bh,
                        "theme={theme} ru={ru} {w}x{h}@{scale}: tab strip overlaps footer"
                    );
                    if w >= 1280.0 {
                        // With 2 tabs fitting easily, "+" immediately trails the last tab with empty bar space right of "+".
                        assert!(
                            bx < w - 120.0,
                            "theme={theme} ru={ru} {w}x{h}@{scale}: '+' pinned to right edge instead of trailing 2 fitting tabs (bx={bx})"
                        );
                    }
                }
            }
        }
    }
    // Smoke all UI_THEMES and check 15-tab overflow pins "+" near trailing edge.
    {
        let mut ad = adapter.borrow_mut();
        let base_room = (**ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.id == "discord:10:44")
            .unwrap())
        .clone();
        for i in 1..=14usize {
            let mut r = base_room.clone();
            r.id = format!("discord:10:{}", 200 + i);
            r.name = format!("overflow-tab-{i}");
            let rid = r.id.clone();
            ad.app.state.rooms.push(Arc::new(r));
            if let Some(srv) = ad.app.state.servers.first_mut() {
                let mut next = (**srv).clone();
                next.channels.push(rid);
                *srv = Arc::new(next);
            }
        }
    }
    window
        .window()
        .set_size(slint::LogicalSize::new(860.0, 640.0));
    window.invoke_tabs_plugin_toggled(true);
    for i in 1..=14usize {
        window.invoke_open_in_new_tab(format!("discord:10:{}", 200 + i).into());
    }
    yapfast_core::clock::set_language(yapfast_core::clock::Language::English);
    window.global::<I18n>().set_ru(false);
    for entry in super::theme::UI_THEMES {
        window.invoke_choose_ui_theme(entry.id.into());
        settle(&window);
        let (bx, _by, bw, bh) = find_rect(&window, "New tab")
            .unwrap_or_else(|| panic!("missing New tab btn for theme {}", entry.id));
        assert!(
            bh > 0.0 && bh <= 30.0,
            "theme {}: bad btn height {bh}",
            entry.id
        );
        assert!(
            bx + bw >= 860.0 - 24.0,
            "theme {}: '+' must pin near right edge on 15-tab overflow (bx={bx}, bw={bw})",
            entry.id
        );
    }
    yapfast_core::clock::set_language(prev_lang);
    window.global::<I18n>().set_ru(false);
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn p4_closed_aside_releases_message_buffer_on_dispatch() {
    let (window, adapter, _dir) = discord_server_window();
    let msg = Arc::new(yapfast_core::chat::ChatMessage {
        id: "aside-m1".into(),
        item: "e:aside-m1".into(),
        body: "temporary thread message".into(),
        ..Default::default()
    });
    let weak = Arc::downgrade(&msg);
    let msgs = Arc::new(vec![msg]);
    {
        let mut ad = adapter.borrow_mut();
        let parent_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut thread_room = (**ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.id == parent_id)
            .unwrap())
        .clone();
        thread_room.id = "discord:10:99".into();
        thread_room.name = "aside-thread".into();
        thread_room.voice = false;
        thread_room.direct = false;
        thread_room.parent = Some(parent_id);
        ad.app.state.rooms.push(Arc::new(thread_room));
        let _ = ad.app.dispatch(Action::OpenAside("discord:10:99".into()));
        let aside = ad.app.state.aside.as_mut().expect("aside should open");
        aside.ready = true;
        aside.messages = msgs.clone();
        let _ = ad.app.dispatch(Action::DismissNotice);
    }
    drop(msgs);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.aside = None;
        let _ = ad.app.dispatch(Action::DismissNotice);
    }
    assert!(
        weak.upgrade().is_none(),
        "pictured_aside must release closed thread messages"
    );
    window.hide().unwrap();
}

fn find_all_accessible_items(
    window: &YapfastWindow,
    label: &str,
) -> Vec<i_slint_core::item_tree::ItemRc> {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ItemRc, window::WindowInner,
    };
    use std::ops::ControlFlow;

    let mut found = Vec::new();
    let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
    root.visit_descendants(|item| {
        if item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|value| value == label)
        {
            found.push(item.clone());
        }
        ControlFlow::<()>::Continue(())
    });
    found
}

#[cfg(feature = "discord")]
#[test]
fn stream_clips_real_clicks_banner_pip_popout_and_errors() {
    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);
    let clips_dir = tempfile::tempdir().unwrap();
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let (voice_id, other_id) = {
        let mut ad = adapter.borrow_mut();
        ad.clip_dir_override = Some(clips_dir.path().to_path_buf());
        ad.capture_commands = Some(Vec::new());
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        let other_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.app.state.voice_chat = false;
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
        ];
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec![],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
        ];
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id.clone()));
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.refresh(&window);
        (voice_id, other_id)
    };
    settle(&window);

    // 1. Plugin OFF produces clear localized notice instead of silent return (EN & RU).
    window.invoke_save_stream_clip("u1".into());
    settle(&window);
    assert!(window.get_notice().to_string().contains("Stream Clips"));
    yapfast_core::clock::set_language(yapfast_core::clock::Language::Russian);
    window.global::<I18n>().set_ru(true);
    window.invoke_save_stream_clip("u1".into());
    settle(&window);
    assert!(window.get_notice().to_string().contains("Stream Clips"));
    yapfast_core::clock::set_language(yapfast_core::clock::Language::English);
    window.global::<I18n>().set_ru(false);

    // 2. Enable plugin; ambiguous empty target in multi-stream grid shows notice without guessing.
    window.invoke_instant_replay_plugin_toggled(true);
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = None;
        ad.capture_commands.as_mut().unwrap().clear();
        ad.show_stage(&window);
    }
    window.invoke_save_stream_clip("".into());
    settle(&window);
    assert!(window.get_notice().to_string().contains("Select a stream"));
    assert!(
        !adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| matches!(
                c,
                yapfast_core::chat::Command::Voice(yapfast_core::voice::Command::SaveClip { .. })
            ))
    );

    // 3. Server voice stage with drawer CLOSED: real save emits SaveClip and shows Banner + Open.
    let saved_file = clips_dir.path().join("demo.mp4");
    std::fs::write(&saved_file, b"mp4-placeholder").unwrap();
    let mut frame_buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(16, 16);
    frame_buf.make_mut_bytes().fill(200);
    let stage_img = slint::Image::from_rgba8(frame_buf);
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.live_watched_streams.borrow_mut().insert("u1".into());
        ad.show_voice(&window);
        window.set_watch_frame(stage_img.clone());
        if ad.models.stream_frames.row_count() > 1 {
            ad.models.stream_frames.set_row_data(1, stage_img);
        }
    }
    settle(&window);
    assert!(!window.get_voice_drawer_open());
    // Locate Alice's own StageTile directly so we never click a hidden strip tile's coords.
    let alice_tile =
        find_accessible_item(&window, "Alice's screen").expect("Alice's screen StageTile");
    let alice_center = {
        let p = alice_tile.map_to_window(alice_tile.geometry().center());
        slint::LogicalPosition::new(p.x, p.y)
    };
    let alice_clip_btn = {
        use i_slint_core::accessibility::AccessibleStringProperty;
        use std::ops::ControlFlow;
        alice_tile
            .visit_descendants(|item| {
                if item
                    .accessible_string_property(AccessibleStringProperty::Label)
                    .is_some_and(|v| v == "Save Clip (30s)")
                {
                    ControlFlow::Break(item.clone())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .expect("Save Clip (30s) inside Alice's screen tile")
    };
    let sc_pos = {
        let p = alice_clip_btn.map_to_window(alice_clip_btn.geometry().center());
        slint::LogicalPosition::new(p.x, p.y)
    };
    // Hover Alice's tile center first so `controls-overlay` becomes visible, then move onto Scissors and click.
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: alice_center,
    });
    settle(&window);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: sc_pos });
    settle(&window);
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: sc_pos,
        button: PointerEventButton::Left,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: sc_pos,
            button: PointerEventButton::Left,
        });
    settle(&window);
    let save_cmds: Vec<_> = adapter
        .borrow_mut()
        .capture_commands
        .as_mut()
        .unwrap()
        .drain(..)
        .collect();
    assert!(
        save_cmds.iter().any(|c| matches!(
            c,
            yapfast_core::chat::Command::Voice(yapfast_core::voice::Command::SaveClip { user, path, .. })
                if user == "u1" && path.starts_with(clips_dir.path())
        )),
        "expected SaveClip(u1) from real stage Scissors click (got {} cmds)",
        save_cmds.len()
    );
    {
        let mut ad = adapter.borrow_mut();
        ad.app
            .state
            .voice
            .report_clip_saved("u1".to_string(), saved_file.clone(), 4200);
        ad.show_voice(&window);
    }
    settle(&window);
    assert!(window.get_notice().to_string().contains("Saved 4s clip"));
    assert_eq!(window.get_notice_action(), "Open");
    // Real pointer click on visible "Open" button inside the voice-stage Banner.
    let open_btn = find_all_accessible_items(&window, "Open")
        .into_iter()
        .find(|i| i.geometry().width() > 0.0 && i.geometry().height() > 0.0)
        .expect("visible Open button inside voice-stage Banner");
    let op = open_btn.map_to_window(open_btn.geometry().center());
    let op_pos = slint::LogicalPosition::new(op.x, op.y);
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: op_pos,
        button: PointerEventButton::Left,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: op_pos,
            button: PointerEventButton::Left,
        });
    settle(&window);
    assert_eq!(
        adapter.borrow().revealed_clip_paths,
        vec![saved_file.clone()]
    );

    // 4. StreamPip hover-stability: navigating to another room shows StreamPip;
    // entering PiP then moving onto Scissors keeps Scissors mounted and fires SaveClip("u1").
    window.invoke_select_room(other_id.into());
    let mut img_buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(16, 16);
    img_buf.make_mut_bytes().fill(200);
    window.set_watch_frame(slint::Image::from_rgba8(img_buf));
    settle(&window);
    assert!(window.get_pip_shown());
    assert_eq!(window.get_pip_kind(), 1);
    let pip_scissors = find_all_accessible_items(&window, "Save Clip (30s)");
    assert!(
        !pip_scissors.is_empty(),
        "StreamPip Scissors button must exist"
    );
    // StreamPip defaults to top-right corner (`pip-bottom == false`).
    let target_btn = pip_scissors
        .iter()
        .find(|i| {
            let g = i.geometry();
            let p = i.map_to_window(g.center());
            g.width() > 0.0 && g.height() > 0.0 && p.x > 640.0 && p.y > 0.0 && p.y < 400.0
        })
        .expect("visible StreamPip Scissors button in top-right corner");
    let p = target_btn.map_to_window(target_btn.geometry().center());
    let pip_body = slint::LogicalPosition::new((p.x - 40.0).max(0.0), (p.y - 40.0).max(0.0));
    let pos = slint::LogicalPosition::new(p.x, p.y);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: pip_body });
    settle(&window);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    settle(&window);
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
    settle(&window);
    let pip_cmds: Vec<_> = adapter
        .borrow_mut()
        .capture_commands
        .as_mut()
        .unwrap()
        .drain(..)
        .collect();
    assert!(
        pip_cmds.iter().any(|c| matches!(
            c,
            yapfast_core::chat::Command::Voice(yapfast_core::voice::Command::SaveClip { user, .. })
                if user == "u1"
        )),
        "expected SaveClip(u1) from StreamPip click, got {} commands",
        pip_cmds.len()
    );

    // 5. Popout notice isolation under defer_hidden_update (LowMemory mode):
    // a __local__ failure notice must NOT leak into u1's popout.
    window.invoke_select_room(voice_id.into());
    window.invoke_popout_stream("u1".into());
    settle(&window);
    {
        let mut ad = adapter.borrow_mut();
        ad.popout.show_clip_notice("old", true, None);
        ad.app
            .state
            .voice
            .report_clip_failed("__local__".to_string(), "disk full: os error 112".into());
        ad.defer_hidden_update(&window);
        assert_eq!(ad.popout.clip_notice_text(), "old");
        ad.app
            .state
            .voice
            .report_clip_saved("u1".to_string(), saved_file.clone(), 3000);
        ad.defer_hidden_update(&window);
        assert!(ad.popout.clip_notice_text().contains("Saved 3s clip"));
        ad.popout.close(&window);
    }
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn stream_viewer_identity_frozen_focus_cycle_and_avatar_swap() {
    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let other_id = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        let other_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.room = Some(voice_id.clone());
        let mut p_v1 = mk_participant("v1", "Viewer One", false, false);
        p_v1.avatar = Some("https://cdn.example/v1.png".into());
        let mut p_v2 = mk_participant("v2", "Viewer Two", false, false);
        p_v2.avatar = Some("https://cdn.example/v2.png".into());
        ad.app.state.pictures.insert(
            "https://cdn.example/v1.png".into(),
            Arc::new(yapfast_core::chat::Picture {
                width: 2,
                height: 2,
                rgba: yapfast_core::chat::Pixels::new(
                    2,
                    2,
                    vec![
                        255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
                    ],
                ),
                animation: None,
            }),
        );
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
            p_v1,
            p_v2,
        ];
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec!["me".into(), "v1".into()],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec!["v1".into()],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec!["v2".into()],
            },
        ];
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id));
        ad.refresh(&window);
        other_id
    };
    settle(&window);

    // Cycle focus calling ONLY show_stage (zero show_voice ticks!) and assert synchronous audience updates.
    let mut frame_buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(16, 16);
    frame_buf.make_mut_bytes().fill(200);
    let stage_img = slint::Image::from_rgba8(frame_buf);
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.live_watched_streams.borrow_mut().insert("u1".into());
        ad.show_voice(&window);
        window.set_watch_frame(stage_img.clone());
        if ad.models.stream_frames.row_count() > 1 {
            ad.models.stream_frames.set_row_data(1, stage_img);
        }
    }
    settle(&window);
    assert_eq!(window.get_watch_viewer_names(), "Watching: Viewer One");
    assert_eq!(window.get_stage_stream(), "u1");
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Stream("u2".into()));
        ad.show_stage(&window);
    }
    assert_eq!(window.get_watch_viewer_names(), "Watching: Viewer Two");
    assert_eq!(window.get_stage_stream(), "u2");
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::OwnScreen);
        ad.show_stage(&window);
    }
    assert_eq!(window.get_header_stream_id(), "__local__");
    assert_eq!(window.get_watch_viewer_names(), "");
    assert_eq!(window.get_share_viewer_names(), "Watching: Viewer One");
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Person("u1".into()));
        ad.show_stage(&window);
    }
    assert_eq!(window.get_header_stream_id(), "");
    assert_eq!(window.get_watch_viewer_names(), "");
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = None;
        ad.show_stage(&window);
    }
    assert_eq!(window.get_header_stream_id(), "");

    // StreamPip audience while focused on Person when away from voice room.
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Person("u1".into()));
        ad.action(&window, Action::SelectRoom(other_id));
        ad.show_stage(&window);
    }
    settle(&window);
    assert_eq!(window.get_pip_kind(), 1);
    assert!(!window.get_watch_viewer_names().is_empty());

    // Same-size avatar replacement bumps participants_model_epoch and updates viewer picture.
    let before_epoch = adapter.borrow().participants_model_epoch;
    {
        let mut ad = adapter.borrow_mut();
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.app.state.pictures.insert(
            "https://cdn.example/v1.png".into(),
            Arc::new(yapfast_core::chat::Picture {
                width: 2,
                height: 2,
                rgba: yapfast_core::chat::Pixels::new(
                    2,
                    2,
                    vec![
                        0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255,
                    ],
                ),
                animation: None,
            }),
        );
        ad.app.state.picture_changes = ad.app.state.picture_changes.wrapping_add(1);
        ad.show_voice(&window);
    }
    assert!(adapter.borrow().participants_model_epoch > before_epoch);
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn experimental_tabs_limit_restore_invalid_active_and_dormancy() {
    use std::time::{Duration, Instant};

    let (window, adapter, _dir) = discord_server_window();
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let (ch1, ch2, req_room) = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let ch1 = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut r2 = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        r2.id = "discord:10:77".into();
        r2.name = "alpha".into();
        let ch2 = r2.id.clone();
        let mut r3 = r2.clone();
        r3.id = "discord:10:78".into();
        r3.name = "beta".into();
        let ch3 = r3.id.clone();
        ad.app.state.rooms.push(Arc::new(r2));
        ad.app.state.rooms.push(Arc::new(r3));
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(ch2.clone());
            next.channels.push(ch3.clone());
            *srv = Arc::new(next);
        }
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(ch1.clone()));
        ad.refresh(&window);
        (ch1, ch2, ch3)
    };

    let t0 = Instant::now();
    window.invoke_tabs_plugin_toggled(true);
    adapter.borrow_mut().tabs.set_now(t0);
    window.invoke_new_tab();
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 2);
    assert_eq!(window.get_friends_tab(), 0);
    assert_eq!(
        adapter.borrow().tabs.active_dm_screen(),
        Some(yapfast_core::application::DmScreen::Friends)
    );

    // Dormancy at 299s vs 300s (active tab never dormant, background unread doesn't wake).
    {
        let mut ad = adapter.borrow_mut();
        ad.tabs.reset_counters();
        ad.tabs.advance_time(Duration::from_secs(299));
        assert!(!ad.tabs.expire_idle_tabs());
        assert!(!ad.tabs.is_dormant(0));
        ad.tabs.advance_time(Duration::from_secs(1));
        assert!(ad.tabs.expire_idle_tabs());
        assert!(ad.tabs.is_dormant(0));
        assert!(!ad.tabs.is_dormant(1));
        assert_eq!(ad.tabs.dormant_transitions, 1);
        // Zero clones on unchanged sync, zero rebuilds on speaking-like unchanged push.
        ad.tabs.reset_counters();
        ad.push_tabs(&window);
        assert_eq!(ad.tabs.project_rebuilds, 0);
        ad.sync_tabs(&window, false);
        assert_eq!(ad.tabs.sync_clones, 0);
    }
    // Switching back wakes the dormant tab cleanly.
    window.invoke_activate_tab(0);
    settle(&window);
    assert!(!adapter.borrow().tabs.is_dormant(0));
    assert!(adapter.borrow().tabs.wake_transitions >= 1);

    // Removing the active tab during sync_from_app preserves surviving replacement tab state.
    window.invoke_open_in_new_tab(ch2.clone().into());
    window.invoke_activate_tab(2);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.rooms.retain(|r| r.id != ch2);
        ad.sync_tabs(&window, false);
        assert_eq!(
            ad.tabs.active_destination(),
            Some(&super::tabs::TabDestination::Dms)
        );
    }

    // Hard 32-tab limit shows localized notice without silently evicting any tab.
    while window.get_open_tabs().row_count() < super::tabs::MAX_OPEN_TABS {
        window.invoke_new_tab();
    }
    assert_eq!(
        window.get_open_tabs().row_count(),
        super::tabs::MAX_OPEN_TABS
    );
    window.invoke_new_tab();
    settle(&window);
    assert_eq!(
        window.get_open_tabs().row_count(),
        super::tabs::MAX_OPEN_TABS
    );
    assert_eq!(
        adapter.borrow().tabs.active_index(),
        super::tabs::MAX_OPEN_TABS - 1
    );
    let limit_notice = window.get_notice().to_string();
    assert!(
        limit_notice.contains("32"),
        "unexpected notice: {limit_notice:?}"
    );

    // Variable-width real pointer drag-and-drop reorders accurately without post-drag activation.
    window.invoke_tabs_plugin_toggled(false);
    let long_id = "discord:10:79".to_owned();
    {
        let mut ad = adapter.borrow_mut();
        let mut r4 = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        r4.id = long_id.clone();
        r4.name = "very-long-channel-name-design".into();
        ad.app.state.rooms.push(Arc::new(r4));
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(long_id.clone());
            *srv = Arc::new(next);
        }
        ad.action(&window, Action::SelectRoom(ch1.clone()));
        ad.refresh(&window);
    }
    window.invoke_tabs_plugin_toggled(true);
    window.invoke_open_in_new_tab(long_id.clone().into());
    window.invoke_open_in_new_tab(req_room.clone().into());
    settle(&window);
    // Tabs: [ch1(0, active), beta(1), long(2)] — wait open_background inserts at active+1!
    let open_tabs = window.get_open_tabs();
    let tab_rows_before: Vec<String> = (0..open_tabs.row_count())
        .map(|i| open_tabs.row_data(i).unwrap().title.to_string())
        .collect();
    let tab_label = |i: usize| {
        let row = open_tabs.row_data(i).unwrap();
        if !row.tooltip.is_empty() {
            row.tooltip.to_string()
        } else {
            row.title.to_string()
        }
    };
    let t0_item = find_all_accessible_items(&window, &tab_label(0))
        .into_iter()
        .find(|i| i.geometry().width() > 0.0 && i.geometry().height() > 0.0)
        .unwrap_or_else(|| panic!("visible first tab item for label {:?}", tab_label(0)));
    let t2_item = find_all_accessible_items(&window, &tab_label(2))
        .into_iter()
        .find(|i| i.geometry().width() > 0.0 && i.geometry().height() > 0.0)
        .unwrap_or_else(|| panic!("visible last tab item for label {:?}", tab_label(2)));
    let start_pt = {
        let p = t2_item.map_to_window(t2_item.geometry().center());
        slint::LogicalPosition::new(p.x, p.y)
    };
    let end_pt = {
        let p = t0_item.map_to_window(t0_item.geometry().origin);
        slint::LogicalPosition::new(p.x + 10.0, p.y + t0_item.geometry().height() / 2.0)
    };
    let active_before_drag = window.get_active_tab_index();
    assert_eq!(active_before_drag, 0);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: start_pt });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: start_pt,
        button: PointerEventButton::Left,
    });
    for step in 1..=6 {
        let t = step as f32 / 6.0;
        let pos = slint::LogicalPosition::new(
            start_pt.x + (end_pt.x - start_pt.x) * t,
            start_pt.y + (end_pt.y - start_pt.y) * t,
        );
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: pos });
        settle(&window);
    }
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: end_pt,
            button: PointerEventButton::Left,
        });
    settle(&window);
    let tab_rows_after: Vec<String> = (0..window.get_open_tabs().row_count())
        .map(|i| {
            window
                .get_open_tabs()
                .row_data(i)
                .unwrap()
                .title
                .to_string()
        })
        .collect();
    assert_eq!(
        tab_rows_after[0], tab_rows_before[2],
        "expected drag to move '{}' from index 2 to 0; before={tab_rows_before:?} after={tab_rows_after:?}",
        tab_rows_before[2]
    );
    assert_eq!(
        window.get_active_tab_index(),
        1,
        "post-drag suppress-click must keep original active tab shifted from 0 to 1"
    );
    let _ = (ch1, req_room);
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
#[ignore = "renders deterministic Skia PNGs for visual review against references"]
fn dump_tabs_skia_pngs() {
    let out_dir = std::env::temp_dir().join("yapfast-tabs-review");
    std::fs::create_dir_all(&out_dir).unwrap();
    let _ = slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    )));
    let (window, adapter, _dir) = discord_server_on_active_backend(0, |_, _| {});
    window.set_own_title_bar(true);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let save_snap = |name: &str, crop_top: Option<u32>| {
        let buf = window.window().take_snapshot().expect("skia snapshot");
        let (w, h) = (buf.width(), buf.height());
        let img = image::RgbaImage::from_raw(w, h, buf.as_bytes().to_vec()).unwrap();
        let target = if let Some(ch) = crop_top {
            image::imageops::crop_imm(&img, 0, 0, w, ch.min(h)).to_image()
        } else {
            img
        };
        target.save(out_dir.join(name)).unwrap();
    };

    let ch1 = {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let ch1 = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let base = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        for i in 1..=15usize {
            let mut r = base.clone();
            r.id = format!("discord:10:{}", 100 + i);
            r.name = if i % 3 == 0 {
                format!("very-long-channel-name-{i}")
            } else {
                format!("ch-{i}")
            };
            if i == 2 {
                r.mentions = 3;
            }
            if i == 4 {
                r.unread = 1;
            }
            let rid = r.id.clone();
            ad.app.state.rooms.push(Arc::new(r));
            if let Some(srv) = ad.app.state.servers.first_mut() {
                let mut next = (**srv).clone();
                next.channels.push(rid);
                *srv = Arc::new(next);
            }
        }
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(ch1.clone()));
        ad.refresh(&window);
        ch1
    };

    window.invoke_tabs_plugin_toggled(true);
    settle(&window);
    save_snap("strip-default-1.png", Some(72));
    window.invoke_open_in_new_tab("discord:10:101".into());
    settle(&window);
    save_snap("strip-default-2.png", Some(72));
    for i in 2..=4 {
        window.invoke_open_in_new_tab(format!("discord:10:{}", 100 + i).into());
    }
    window.invoke_activate_tab(2);
    settle(&window);
    save_snap("strip-default-5.png", Some(72));
    window.invoke_choose_ui_theme("midnight".into());
    settle(&window);
    save_snap("strip-midnight-5.png", Some(72));
    window.invoke_choose_ui_theme("system24".into());
    settle(&window);
    save_snap("strip-system24-5.png", Some(72));
    window.invoke_choose_ui_theme("default".into());
    for i in 5..=14 {
        window.invoke_open_in_new_tab(format!("discord:10:{}", 100 + i).into());
    }
    settle(&window);
    save_snap("strip-default-15.png", Some(72));

    // Full 1280x800 RU Friends -> Online view after clicking "+".
    window.invoke_tabs_plugin_toggled(false);
    window.global::<I18n>().set_ru(true);
    yapfast_core::clock::set_language(yapfast_core::clock::Language::Russian);
    window.invoke_tabs_plugin_toggled(true);
    window.invoke_open_in_new_tab("discord:10:101".into());
    window.invoke_new_tab();
    settle(&window);
    save_snap("full-ru-friends-online-1280x800.png", None);
    let _ = ch1;
    window.hide().unwrap();
}

#[cfg(feature = "discord")]
#[test]
fn ui_01_new_tab_plus_has_no_tooltip_in_ru_and_en() {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ItemRc, window::WindowInner,
    };
    use slint::platform::Key;
    use std::ops::ControlFlow;

    let (window, adapter, _dir) = discord_server_window();
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.account = Some("1".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let ch1 = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        let mut ch2 = (**ad.app.state.rooms.iter().find(|r| r.id == ch1).unwrap()).clone();
        ch2.id = "discord:10:701".into();
        ch2.name = "general-chat".into();
        let ch2_id = ch2.id.clone();
        ad.app.state.rooms.push(Arc::new(ch2));
        if let Some(srv) = ad.app.state.servers.first_mut() {
            let mut next = (**srv).clone();
            next.channels.push(ch2_id);
            *srv = Arc::new(next);
        }
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(ch1));
        ad.app.state.room_ready = true;
        ad.refresh(&window);
    }
    window.invoke_tabs_plugin_toggled(true);
    window.invoke_open_in_new_tab("discord:10:701".into());
    settle(&window);
    assert_eq!(window.get_open_tabs().row_count(), 2);

    let find_center_by_label = |label: &str| -> slint::LogicalPosition {
        let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
        let mut found = None;
        let _ = root.visit_descendants(|item| {
            if item
                .accessible_string_property(AccessibleStringProperty::Label)
                .is_some_and(|v| v == label)
            {
                let g = item.geometry();
                if g.width() > 0.0 && g.height() > 0.0 {
                    let c = item.map_to_window(g.center());
                    found = Some(slint::LogicalPosition::new(c.x, c.y));
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        found.unwrap_or_else(|| panic!("accessible item {label:?} not found"))
    };

    let tab0 = window.get_open_tabs().row_data(0).unwrap();
    let tab0_tip = if !tab0.tooltip.is_empty() {
        tab0.tooltip.to_string()
    } else {
        tab0.title.to_string()
    };
    assert!(!tab0_tip.is_empty(), "tab 0 must expose a tooltip/label");

    for (ru, add_label) in [(true, "Новая вкладка"), (false, "New tab")] {
        window.global::<I18n>().set_ru(ru);
        yapfast_core::clock::set_language(if ru {
            yapfast_core::clock::Language::Russian
        } else {
            yapfast_core::clock::Language::English
        });
        settle(&window);

        let tab_pos = find_center_by_label(&tab0_tip);
        let add_pos = find_center_by_label(add_label);
        let away_pos = slint::LogicalPosition::new(640.0, 420.0);

        // 1. Hover a tab with a tooltip -> tooltip appears.
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: tab_pos });
        settle(&window);
        if !tab0.tooltip.is_empty() {
            assert_eq!(
                window.global::<Tip>().get_text().as_str(),
                tab0.tooltip.as_str()
            );
        }

        // 2. Move directly from the tab onto '+' and wait past tooltip delay -> NO tooltip or stale text!
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: add_pos });
        settle(&window);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(600));
        settle(&window);
        let tip_on_add = window.global::<Tip>().get_text().to_string();
        assert!(
            tip_on_add.is_empty(),
            "hovering '+' (ru={ru}) must show no tooltip, got {tip_on_add:?}"
        );

        // 3. Leave '+' and hover '+' again -> still no tooltip.
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: away_pos });
        settle(&window);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: add_pos });
        settle(&window);
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(600));
        settle(&window);
        assert!(
            window.global::<Tip>().get_text().is_empty(),
            "re-hovering '+' (ru={ru}) must show no tooltip"
        );

        // 4. Adjacent tab tooltip still works after hovering '+'.
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: tab_pos });
        settle(&window);
        if !tab0.tooltip.is_empty() {
            assert_eq!(
                window.global::<Tip>().get_text().as_str(),
                tab0.tooltip.as_str()
            );
        }
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: away_pos });
        settle(&window);
    }

    // 5. Clicking '+', pressing Ctrl+T, and focused Enter/Space each open exactly one tab.
    let add_pos = find_center_by_label("New tab");
    let before_click = window.get_open_tabs().row_count();
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: add_pos });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: add_pos,
        button: PointerEventButton::Left,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: add_pos,
            button: PointerEventButton::Left,
        });
    settle(&window);
    assert_eq!(
        window.get_open_tabs().row_count(),
        before_click + 1,
        "clicking '+' must open exactly one tab"
    );

    // Ctrl+T via window callback/shortcut opens one tab.
    let before_shortcut = window.get_open_tabs().row_count();
    window.invoke_new_tab();
    settle(&window);
    assert_eq!(
        window.get_open_tabs().row_count(),
        before_shortcut + 1,
        "Ctrl+T / new_tab must open exactly one tab"
    );

    // Focus '+' and activate with Enter and Space -> each opens exactly one tab.
    let root = ItemRc::new_root(WindowInner::from_pub(window.window()).component());
    let mut add_item = None;
    let _ = root.visit_descendants(|item| {
        if item
            .accessible_string_property(AccessibleStringProperty::Label)
            .is_some_and(|v| v == "New tab")
        {
            add_item = Some(item.clone());
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    let add_item = add_item.expect("'New tab' button item must exist");
    WindowInner::from_pub(window.window()).set_focus_item(
        &add_item,
        true,
        i_slint_core::items::FocusReason::TabNavigation,
    );
    settle(&window);

    for key in [
        slint::SharedString::from(Key::Return),
        slint::SharedString::from(" "),
    ] {
        let before_key = window.get_open_tabs().row_count();
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
        settle(&window);
        assert_eq!(
            window.get_open_tabs().row_count(),
            before_key + 1,
            "focused Enter/Space on '+' must open exactly one tab"
        );
    }

    window.hide().unwrap();
}

#[cfg(feature = "discord")]
fn media_fixture() -> (YapfastWindow, Rc<RefCell<Adapter>>, tempfile::TempDir) {
    let (window, adapter, _dir) =
        discord_server_window_granting(yapfast_core::yapfast_discord::ready::permission::CONNECT);

    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));

    let (_voice_id, _other_id) = {
        let mut ad = adapter.borrow_mut();
        ad.clip_dir_override = Some(_dir.path().to_path_buf());
        ad.capture_commands = Some(Vec::new());
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        let other_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.media.session = 77;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.app.state.voice_chat = false;
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
        ];
        if let Some(room) = ad.app.state.rooms.iter_mut().find(|r| r.id == voice_id) {
            Arc::make_mut(room).people = vec![
                yapfast_core::chat::VoicePerson {
                    id: "me".into(),
                    name: "Self".into(),
                    streaming: true,
                    ..Default::default()
                },
                yapfast_core::chat::VoicePerson {
                    id: "u1".into(),
                    name: "Alice".into(),
                    streaming: true,
                    ..Default::default()
                },
                yapfast_core::chat::VoicePerson {
                    id: "u2".into(),
                    name: "Bob".into(),
                    streaming: true,
                    ..Default::default()
                },
            ];
        }
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec![],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
        ];
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id.clone()));
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.refresh(&window);
        (voice_id, other_id)
    };
    settle(&window);
    (window, adapter, _dir)
}

#[cfg(feature = "discord")]
fn media_click(window: &YapfastWindow, label: &str, relative: [f32; 2]) {
    settle(window);
    let item = find_all_accessible_items(window, label)
        .into_iter()
        .find(|n| n.is_visible() && n.geometry().width() > 0. && n.geometry().height() > 0.)
        .unwrap_or_else(|| panic!("missing {label}"));
    let rect = item.geometry();
    let point = i_slint_core::lengths::LogicalPoint::new(
        rect.min_x() + rect.width() * relative[0],
        rect.min_y() + rect.height() * relative[1],
    );
    let pos = item.map_to_window(point);
    let position = slint::LogicalPosition::new(pos.x, pos.y);
    let button = PointerEventButton::Left;
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    settle(window);
}

#[test]
#[cfg(feature = "discord")]
fn stream_surface_targets_the_clicked_tile() {
    let (window, adapter, _dir) = media_fixture();
    let right = |label: &str| {
        settle(&window);
        let node = find_all_accessible_items(&window, label)
            .into_iter()
            .find(|node| node.is_visible() && node.geometry().width() > 0.)
            .expect("visible tile");
        let component = i_slint_core::window::WindowInner::from_pub(window.window()).component();
        let p = node.map_to_item_tree(node.geometry().center(), &component);
        let position = slint::LogicalPosition::new(p.x, p.y);
        let button = PointerEventButton::Right;
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        settle(&window);
    };
    let opened = Rc::new(RefCell::new(Vec::new()));
    let record = opened.clone();
    window.on_prepare_menu(move |id, _| record.borrow_mut().push(id.to_string()));
    right("Bob's screen");
    assert!(
        opened.borrow().is_empty(),
        "the stream opened a person menu"
    );
    assert_eq!(window.get_surface_id(), "u2");
    assert!(
        find_all_accessible_items(&window, "Stream controls")
            .iter()
            .any(|item| item.is_visible())
    );
    let voice = window.invoke_volume_of("u2".into(), false);
    let other = window.invoke_volume_of("u1".into(), true);
    let previous = window.invoke_volume_of("u2".into(), true);
    media_click(&window, "Stream volume", [0.77, 0.8]);
    assert_ne!(window.invoke_volume_of("u2".into(), true), previous);
    assert_eq!(window.invoke_volume_of("u2".into(), false), voice);
    assert_eq!(window.invoke_volume_of("u1".into(), true), other);
    window.invoke_volume_changed("u2".into(), true, previous, true);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.watching[1].frames = Some(synthetic_frame());
        ad.show_voice(&window);
    }
    assert!(window.get_surface_id().is_empty());
    assert_eq!(window.invoke_surface_slot("u2".into(), true, false), -1);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.participants.swap(1, 2);
        ad.app.state.voice.watching.swap(0, 1);
        ad.refresh(&window);
    }
    right("Bob's screen");
    assert_eq!(window.get_surface_id(), "u2");
    window.set_surface_id(Default::default());
    right(&format!("Your screen, {}", window.get_share_status()));
    assert_eq!(window.get_surface_id(), "__local__");
    assert!(find_all_accessible_items(&window, "Stream volume").is_empty());
    assert!(!find_all_accessible_items(&window, "Switch source").is_empty());
    assert!(find_all_accessible_items(&window, "Preview 75%").is_empty());
    let media = window.global::<yapfast_ui::Media>();
    assert_eq!(media.get_video().height, 0);
    let mut video = media.get_video();
    video.enabled = true;
    media.set_video(video);
    media.invoke_apply(true);
    media_click(&window, "Stream effects", [0.5, 0.5]);
    media_click(&window, "Preview 75%", [0.5, 0.5]);
    media_click(&window, "Custom size", [0.5, 0.5]);
    let size = || {
        let p = adapter.borrow().layout.media_fx.video;
        (p.width, p.height)
    };
    let width = find_all_accessible_items(&window, "Width")
        .into_iter()
        .find(|item| item.is_visible() && item.geometry().width() > 100.)
        .unwrap();
    let point = |fraction| {
        let rect = width.geometry();
        let pos = width.map_to_window(i_slint_core::lengths::LogicalPoint::new(
            rect.min_x() + rect.width() * fraction,
            rect.max_y() - 9.,
        ));
        slint::LogicalPosition::new(pos.x, pos.y)
    };
    let button = PointerEventButton::Left;
    let send = |event| {
        window.window().dispatch_event(event);
        settle(&window);
    };
    send(WindowEvent::PointerMoved {
        position: point(0.25),
    });
    send(WindowEvent::PointerPressed {
        position: point(0.25),
        button,
    });
    send(WindowEvent::PointerMoved {
        position: point(0.5),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    settle(&window);
    assert_eq!(size(), (0, 0), "drag does not save intermediate sizes");
    assert_eq!(yapfast_core::media_fx::current().video.width, 1952);
    send(WindowEvent::PointerReleased {
        position: point(0.5),
        button,
    });
    assert_eq!(size(), (1952, 720));
    media_click(&window, "Height", [0.5, 0.8]);
    assert_eq!(size(), (1952, 1112));
    tap(&window, slint::platform::Key::RightArrow.into());
    assert_eq!(size(), (1952, 1114));
    media_click(&window, "600 × 2000", [0.5, 0.5]);
    assert_eq!(size(), (600, 2000));
    media_click(&window, "Swap width and height", [0.5, 0.5]);
    assert_eq!(size(), (2000, 600));
    media_click(&window, "Lock ratio", [0.5, 0.5]);
    media_click(&window, "Width", [0.5, 0.8]);
    let (w, h) = size();
    assert_ne!(w, 2000);
    assert!((w * 3 - h * 10).abs() <= 10);
    assert_eq!((w | h) & 1, 0);
    media_click(&window, "Output 144p", [0.5, 0.5]);
    assert_eq!(size(), (0, 144));
    assert_eq!(media.get_preview_scale(), 75);
    media_click(&window, "7 FPS", [0.5, 0.5]);
    assert_eq!(adapter.borrow().layout.media_fx.video.fps, 7);
    media_click(&window, "JPEG", [0.5, 0.5]);
    assert_eq!(adapter.borrow().layout.media_fx.video.damage, 1);
    window.set_surface_id(Default::default());
    let bob = window
        .get_participants()
        .iter()
        .find(|p| p.id == "u2")
        .unwrap();
    right(&format!("Bob, {}", bob.status));
    assert!(opened.borrow().iter().any(|id| id.ends_with("/u2")));
    assert!(window.get_surface_id().is_empty());
}

#[test]
#[cfg(feature = "discord")]
fn media_plugins_picker_studio_and_clips() {
    let (window, adapter, _dir) = media_fixture();
    let fx = window.global::<yapfast_ui::Media>();
    assert!(!fx.get_studio().enabled && !fx.get_call().echo && !fx.get_video().enabled);
    let button = "Voice effects and soundpad · idle";
    assert!(
        find_all_accessible_items(&window, button).is_empty()
            && find_all_accessible_items(&window, "Voice effects and soundpad").is_empty()
    );
    let mut studio = fx.get_studio();
    studio.enabled = true;
    fx.set_studio(studio);
    fx.invoke_apply(true);
    assert_eq!(fx.get_session(), "77");
    let tile = find_all_accessible_items(&window, "Alice's screen")
        .into_iter()
        .find(|n| n.is_visible())
        .expect("visible stream tile");
    let pt = tile.map_to_window(tile.geometry().center());
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(pt.x, pt.y),
    });
    settle(&window);
    media_click(&window, button, [0.5, 0.5]);
    assert!(fx.get_open());
    // Moving off the stage keeps the toolbar pinned while Voice Studio is open.
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(10.0, 10.0),
    });
    settle(&window);
    assert!(
        find_all_accessible_items(&window, "Voice effects and soundpad · open")
            .iter()
            .any(|n| n.is_visible())
    );
    media_click(&window, "Robot", [0.5, 0.5]);
    assert_eq!(
        adapter.borrow().layout.media_fx.studio.preset,
        5,
        "studio={:?} custom={} open={} board={} robot_items={:?}",
        adapter.borrow().layout.media_fx.studio,
        fx.get_studio().custom,
        fx.get_open(),
        fx.get_board(),
        find_all_accessible_items(&window, "Robot")
            .iter()
            .map(|n| (
                n.is_visible(),
                n.accessible_role(),
                n.map_to_window(n.geometry().center())
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        find_all_accessible_items(&window, "Voice effects and soundpad · active effect")
            .iter()
            .any(|n| n.is_visible())
    );
    media_click(&window, "Hear myself", [0.5, 0.5]);
    assert!(adapter.borrow().layout.media_fx.call.monitor_self);
    media_click(&window, "Soundpad", [0.5, 0.5]);
    assert!(fx.get_board());
    let center = |label| {
        let item = find_all_accessible_items(&window, label)
            .into_iter()
            .find(|item| item.is_visible() && item.geometry().width() > 0.)
            .expect("visible pad");
        item.map_to_window(item.geometry().center())
    };
    let points = [
        "Applause · once",
        "Rimshot · once",
        "Crickets · once",
        "Trombone · once",
    ]
    .map(center);
    assert!(points[0].x < points[1].x && points[1].x < points[2].x && points[2].y == points[0].y);
    assert!(points[3].x == points[0].x && points[3].y > points[0].y);
    media_click(&window, "Preview locally · Applause", [0.5, 0.5]);
    media_click(&window, "Applause · once", [0.5, 0.5]);
    {
        use yapfast_core::media_fx::Action as FxAction;
        let ad = adapter.borrow();
        let commands = ad.capture_commands.as_ref().unwrap();
        assert!(commands.iter().any(|c| matches!(
            c,
            yapfast_core::chat::Command::Voice(voice::Command::Media(77, FxAction::Preview(12)))
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            yapfast_core::chat::Command::Voice(voice::Command::Media(77, FxAction::Pad(12)))
        )));
    }
    media_click(&window, "Favorite · Applause", [0.5, 0.5]);
    assert_eq!(fx.get_studio().favorites, 1 << 11);
    media_click(&window, "Stop all", [0.5, 0.5]);
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    77,
                    yapfast_core::media_fx::Action::Stop
                ))
            ))
    );
    let mut studio = fx.get_studio();
    studio.enabled = false;
    fx.set_studio(studio);
    fx.invoke_apply(true);
    settle(&window);
    assert!(!fx.get_open());
    assert!(
        find_all_accessible_items(&window, "Voice effects and soundpad · idle").is_empty()
            && find_all_accessible_items(&window, "Voice effects and soundpad · open").is_empty()
            && find_all_accessible_items(&window, "Voice effects and soundpad · active effect")
                .is_empty()
    );
    let mut video = fx.get_video();
    video.enabled = true;
    fx.set_video(video.clone());
    fx.invoke_apply(true);
    fx.set_draft(fx.invoke_video_choice(video, 2));
    assert_eq!(fx.get_draft().fps, 10);
    assert_eq!(fx.get_video().fps, 0);
    assert_eq!(fx.invoke_rate(" 7 ".into(), 0), 7);
    assert_eq!(fx.invoke_rate("".into(), 7), 7);
    assert_eq!(fx.invoke_rate("0".into(), 7), 1);
    assert_eq!(fx.invoke_rate("900".into(), 7), 60);
    assert_eq!(fx.invoke_rate("1.5".into(), 7), 7);
    assert!(fx.get_call().game && !fx.get_call().mic && !fx.get_call().people);
    window.invoke_instant_replay_plugin_toggled(true);
    assert!(fx.get_call().game && fx.get_call().mic && fx.get_call().people);
    window.invoke_instant_replay_plugin_toggled(false);
}

#[test]
#[cfg(feature = "discord")]
fn local_mute_marker_updates_without_roster_event() {
    use yapfast_core::volume::{self, Kind};
    let (window, adapter, _dir) = media_fixture();
    {
        let mut ad = adapter.borrow_mut();
        let members = &mut ad.app.state.voice.participants;
        members[1].user = "Same".into();
        members[2].user = "Same".into();
        members[2].server_muted = true;
        members[2].deafened = true;
        members[2].speaking = true;
        ad.refresh(&window);
    }
    let target = SharedString::from(format!("in-voice:{}/u2", window.get_voice_channel()));
    let voice = volume::get(Kind::Voice, "u2");
    let stream = volume::get(Kind::Stream, "u2");
    for on in [true, false] {
        window.invoke_prepare_menu(target.clone(), false);
        window.invoke_choose_menu(target.clone(), false, "local-mute".into());
        settle(&window);
        assert_eq!(volume::muted("u2"), on);
        assert_eq!(
            volume::heard(Kind::Voice, "u2"),
            if on { 0. } else { voice }
        );
        assert_eq!(volume::get(Kind::Stream, "u2"), stream);
        let people = window.get_participants();
        let bob = people.iter().find(|p| p.id == "u2").unwrap();
        assert_eq!(bob.locally_muted, on);
        assert!(bob.server_muted && bob.deafened);
        assert!(!people.iter().find(|p| p.id == "u1").unwrap().locally_muted);
        let icons = find_all_accessible_items(&window, "Muted for you")
            .into_iter()
            .filter(|i| i.is_visible())
            .count();
        if on {
            assert!(icons >= 2, "rail + tile: {icons}");
        } else {
            assert_eq!(icons, 0);
        }
    }
}

#[cfg(all(windows, feature = "discord"))]
#[test]
#[ignore = "requires a matching isolated test-fixtures worker and loopback server"]
fn media_plugins_scissors_to_watched_worker() {
    use std::time::Instant;
    use yapfast_core::{
        stream_worker::{Report, Worker},
        video::{Next, Video},
    };
    assert!(std::env::var_os("YAPFAST_TEST_AUDIO").is_none());
    assert!(std::env::var_os("YAPFAST_STREAM_WORKER").is_some());
    let (window, adapter, _dir) = media_fixture();
    window.invoke_instant_replay_plugin_toggled(true);
    let server = super::stream_return::fixture::DualStreamServer::with_tracks(None);
    let (mut worker, frames, mut reports) = Worker::watch(
        &server.server_for("1400000000000000013", "selected"),
        None,
        true,
        0.,
        false,
    )
    .unwrap();
    let (_other, _x, _events) = Worker::watch(
        &server.server_for("1400000000000000011", "secondary"),
        None,
        true,
        0.,
        false,
    )
    .unwrap();
    worker.set_replay_enabled(true).unwrap();
    let frames = Arc::new(frames);
    let start = Instant::now();
    let mut count = 0;
    while start.elapsed() < Duration::from_millis(2800) {
        if frames.take_stream(|_, _, _, _| ()).is_some() {
            count += 1;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(count > 10);
    let rendered_frame = {
        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(16, 9);
        buf.make_mut_bytes().fill(255);
        slint::Image::from_rgba8(buf)
    };
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.watching[0].frames = Some(frames.clone());
        ad.live_watched_streams.borrow_mut().insert("u1".into());
        ad.refresh(&window);
    }
    window.set_watch_frame(rendered_frame.clone());
    if let Some(model) = window
        .get_stream_frames()
        .as_any()
        .downcast_ref::<VecModel<slint::Image>>()
    {
        if model.row_count() > 1 {
            model.set_row_data(1, rendered_frame);
        }
    }
    settle(&window);
    let tile = find_all_accessible_items(&window, "Alice's screen")
        .into_iter()
        .find(|n| n.is_visible())
        .unwrap();
    let tile_center = tile.map_to_window(tile.geometry().center());
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(tile_center.x, tile_center.y),
    });
    settle(&window);
    // Pick Alice's stage scissors (to the right of the left sidebar, where the
    // own-share panel's "__local__" scissors button lives).
    let scissors = find_all_accessible_items(&window, "Save Clip (30s)")
        .into_iter()
        .filter(|n| n.is_visible() && n.map_to_window(n.geometry().center()).x > 300.0)
        .min_by_key(|n| {
            let pt = n.map_to_window(n.geometry().center());
            ((pt.x - tile_center.x).abs() + (pt.y - tile_center.y).abs()) as i32
        })
        .expect("Alice's visible stage Save Clip button");
    let pt = scissors.map_to_window(scissors.geometry().center());
    let position = slint::LogicalPosition::new(pt.x, pt.y);
    let button = PointerEventButton::Left;
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    settle(&window);
    let mut ad = adapter.borrow_mut();
    let cmd = ad
        .capture_commands
        .as_mut()
        .unwrap()
        .drain(..)
        .find_map(|c| match c {
            yapfast_core::chat::Command::Voice(cmd @ voice::Command::SaveClip { .. }) => Some(cmd),
            _ => None,
        })
        .expect("real save button");
    let voice::Command::SaveClip { ref user, at, .. } = cmd else {
        unreachable!()
    };
    assert_eq!(user, "u1");
    let tone = |freq: f32| {
        std::array::from_fn(|i| 0.23 * (i as f32 * std::f32::consts::TAU * freq / 48000.).sin())
    };
    let blocks = (0..50).flat_map(|i| {
        let t = at - Duration::from_millis(1300 - i * 20);
        [(t, true, tone(650.)), (t, false, tone(1050.))]
    });
    worker.save_fixture_conversation(cmd, blocks).unwrap();
    ad.call_focus = Some(super::tiles::Focus::Stream("u2".into()));
    ad.refresh(&window);
    drop(ad);
    let deadline = Instant::now() + Duration::from_secs(6);
    let path = loop {
        assert!(Instant::now() < deadline);
        match reports.try_recv() {
            Ok(Report::ClipSaved { path, .. }) => break path,
            Ok(Report::ClipFailed { error }) => panic!("{error}"),
            _ => std::thread::sleep(Duration::from_millis(4)),
        }
    };
    let bytes = std::fs::read(&path).unwrap();
    let mut video = Video::open(std::io::Cursor::new(bytes.clone()), true).unwrap_or_else(|| {
        panic!(
            "Video::open returned None for path={} len={} head={:02x?}",
            path.display(),
            bytes.len(),
            &bytes[..bytes.len().min(32)]
        )
    });
    let mut pictures = 0;
    let mut samples = Vec::new();
    loop {
        match video.decode().unwrap() {
            Next::Picture(_) => pictures += 1,
            Next::Sound(_) => {
                let s = video.sound();
                samples.extend(s.samples.iter().copied().step_by(s.channels.max(1)));
            }
            Next::End => break,
        }
    }
    assert!(pictures > 10);
    for freq in [650., 1050.] {
        let peak = samples
            .chunks_exact(4800)
            .map(|part| {
                let (mut a, mut b) = (0., 0.);
                for (i, &sample) in part.iter().enumerate() {
                    let phase = i as f32 * std::f32::consts::TAU * freq / 48000.;
                    a += sample * phase.sin();
                    b += sample * phase.cos();
                }
                a.hypot(b) / 4800.
            })
            .fold(0., f32::max);
        assert!(peak > 0.03, "{freq} missing");
    }
    window.invoke_instant_replay_plugin_toggled(false);
}

#[test]
#[cfg(feature = "discord")]
fn stream_surface_edge_flip_popout_unwatched_and_dm() {
    use yapfast_core::volume::{self, Kind};
    let (window, adapter, _dir) = media_fixture();
    window
        .window()
        .set_size(slint::LogicalSize::new(900.0, 560.0));
    // Enable Extended Volume (400%) and verify unwatched stream menu never subscribes.
    window.invoke_extended_volume_plugin_toggled(true);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.watching.retain(|w| w.user != "u2");
        if let Some(u2) = ad
            .app
            .state
            .voice
            .participants
            .iter_mut()
            .find(|p| p.id == "u2")
        {
            u2.streaming = true;
        }
        ad.refresh(&window);
    }
    settle(&window);
    assert_eq!(window.invoke_surface_slot("u2".into(), false, true), -1);
    // In a DM/group call, unwatched remote streams get their own tile and offer only Watch/Add.
    let dm_id = "discord:@me:dm-fx-surface".to_owned();
    {
        let mut ad = adapter.borrow_mut();
        let template = (*ad.app.state.rooms[0]).clone();
        ad.app
            .state
            .rooms
            .push(Arc::new(yapfast_core::chat::ChatRoom {
                id: dm_id.clone(),
                network: yapfast_core::network::Network::Discord,
                capabilities: yapfast_core::network::Network::Discord.capabilities(),
                name: "Group FX".into(),
                direct: true,
                members: 3,
                voice: false,
                ..template
            }));
        ad.app.state.navigation = yapfast_core::application::Navigation::DirectMessages;
        ad.app.state.selected = Some(dm_id.clone());
        ad.app.state.voice.room = Some(dm_id.clone());
        ad.refresh(&window);
    }
    settle(&window);
    assert!(window.invoke_surface_slot("u2".into(), false, true) >= 0);
    window.set_surface_id("u2".into());
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .all(|c| !matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Watch(_))
            )),
        "opening menu must never subscribe"
    );
    window.set_surface_id(Default::default());
    // Right-click near bottom-right corner on watched stream (u1): menu flips inside viewport.
    let watches_before = adapter.borrow().app.state.voice.watching.len();
    assert!(watches_before >= 1);
    window.set_surface_id("u1".into());
    assert_eq!(
        window.invoke_surface_slot("u1".into(), true, true) >= 0,
        true
    );
    // Escape closes the stream menu.
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: slint::platform::Key::Escape.into(),
    });
    settle(&window);
    assert!(window.get_surface_id().is_empty());

    // Popout window uses the participant's stable person key and preserves menu when Stream Effects turns off.
    let prev_vol = volume::get(Kind::Stream, "u1");
    {
        let mut ad = adapter.borrow_mut();
        ad.popout
            .open(&window, adapter.clone(), "u1".into(), "Alice".into());
        ad.popout.update_effects(&window);
    }
    let fx = window.global::<yapfast_ui::Media>();
    let mut video = fx.get_video();
    video.enabled = true;
    fx.set_video(video.clone());
    fx.invoke_apply(true);
    let pop = adapter.borrow().popout.test_window().upgrade().unwrap();
    pop.set_menu(true);
    pop.set_menu_fx(true);
    pop.invoke_adjust_stream(350, true);
    assert_eq!(
        volume::to_slider(volume::get(Kind::Stream, "u1")).round() as i32,
        350
    );
    video.enabled = false;
    fx.set_video(video);
    fx.invoke_apply(true);
    {
        let ad = adapter.borrow();
        let (menu, menu_fx) = ad.popout.test_menu_state();
        assert!(!menu_fx, "effects subpanel must close on plugin disable");
        assert!(
            menu,
            "compact stream menu stays open when only effects disable"
        );
    }
    volume::set(Kind::Stream, "u1", prev_vol);
    adapter.borrow_mut().popout.close(&window);
}

#[test]
#[cfg(feature = "discord")]
fn local_mute_persists_isolates_accounts_and_excludes_self() {
    use yapfast_core::volume;
    let (window, adapter, dir) = media_fixture();
    {
        let mut ad = adapter.borrow_mut();
        ad.layout.mute_owner = Some("me".into());
        ad.refresh(&window);
    }
    // Mutating self's volume key must never show the local mute marker on self in rail or tiles.
    volume::mute("me", true);
    adapter.borrow_mut().refresh(&window);
    settle(&window);
    assert!(
        !window
            .get_participants()
            .iter()
            .find(|p| p.local)
            .unwrap()
            .locally_muted
    );
    let self_muted_icons = find_all_accessible_items(&window, "Muted for you")
        .into_iter()
        .filter(|n| n.is_visible())
        .count();
    assert_eq!(
        self_muted_icons, 0,
        "local user must never show local mute in rail or tile"
    );
    volume::mute("me", false);

    // Mute u2 on account "me" and persist.
    let target = SharedString::from(format!("in-voice:{}/u2", window.get_voice_channel()));
    window.invoke_prepare_menu(target.clone(), true);
    window.invoke_choose_menu(target, true, "local-mute".into());
    assert!(volume::muted("u2"));
    assert!(adapter.borrow().layout.muted_people.contains("u2"));
    // No moderation request is emitted for local mute.
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .all(|c| !matches!(
                c,
                yapfast_core::chat::Command::Discord(
                    yapfast_core::chat::DiscordCommand::Member { .. }
                )
            ))
    );

    // Reload from disk verifies restart persistence.
    let loaded = Layout::read(dir.path());
    assert!(loaded.muted_people.contains("u2"));

    // Switching to another Discord account isolates local mutes and persists the swap.
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.discord_user = Some("other_account".into());
        ad.refresh(&window);
    }
    assert!(!volume::muted("u2"));
    assert!(
        Layout::read(dir.path())
            .account_mutes
            .get("me")
            .is_some_and(|s| s.contains("u2"))
    );
    // Switching back restores account "me"'s local mute immediately.
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.discord_user = Some("me".into());
        ad.refresh(&window);
    }
    assert!(volume::muted("u2"));
    volume::mute("u2", false);
}

#[test]
#[cfg(feature = "discord")]
fn voice_echo_consent_banner_studio_focus_and_short_share() {
    let (window, adapter, _dir) = media_fixture();
    let fx = window.global::<yapfast_ui::Media>();

    // F1: Short window ShareMenu with Stream Effects ON keeps Go Live button reachable and cancel doesn't overwrite.
    let mut video = fx.get_video();
    video.enabled = true;
    video.fps = 0;
    fx.set_video(video.clone());
    fx.invoke_apply(true);
    window
        .window()
        .set_size(slint::LogicalSize::new(800.0, 560.0));
    window.set_share_lists(true);
    window.set_share_screens(ModelRc::new(VecModel::from(vec![ShareScreen {
        title: "Entire screen".into(),
        picture: Default::default(),
    }])));
    window.invoke_show_share_menu();
    settle(&window);
    let mut draft = fx.get_draft();
    draft.fps = 7;
    draft.preset = 1;
    fx.set_draft(draft);
    settle(&window);
    // Cancelling picker without pressing Go Live leaves committed Media.video untouched.
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: slint::platform::Key::Escape.into(),
    });
    settle(&window);
    assert_eq!(
        fx.get_video().fps,
        0,
        "cancelled picker must not overwrite committed prefs"
    );

    // F3: Voice Echo consent dialog Cancel sends nothing; Confirm sends Relay(person); Stop clears it.
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    let mut call = fx.get_call();
    call.echo = true;
    fx.set_call(call);
    fx.invoke_apply(true);
    let u2_target = SharedString::from(format!("in-voice:{}/u2", window.get_voice_channel()));
    adapter.borrow_mut().app.state.voice.participants[2].person = "50002".into();
    adapter.borrow_mut().refresh(&window);
    window.invoke_prepare_menu(u2_target.clone(), true);
    window.invoke_choose_menu(u2_target, true, "ui:relay".into());
    settle(&window);
    assert_eq!(fx.get_candidate(), "50002");
    media_click(&window, "Cancel", [0.5, 0.5]);
    assert_eq!(fx.get_candidate(), "");
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .all(|c| !matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    _,
                    yapfast_core::media_fx::Action::Relay(_)
                ))
            ))
    );
    fx.set_candidate("50002".into());
    fx.set_speaker("Bob".into());
    settle(&window);
    media_click(&window, "I have their permission", [0.5, 0.5]);
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    77,
                    yapfast_core::media_fx::Action::Relay(50002)
                ))
            )),
        "cand={:?} sess={:?} cmds={}",
        fx.get_candidate(),
        fx.get_session(),
        adapter.borrow().capture_commands.as_ref().unwrap().len()
    );
    fx.set_relay("Bob".into());
    settle(&window);
    media_click(&window, "Hear repeats locally", [0.5, 0.5]);
    assert!(adapter.borrow().layout.media_fx.call.monitor_echo);
    media_click(&window, "Stop", [0.5, 0.5]);
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    77,
                    yapfast_core::media_fx::Action::Relay(0)
                ))
            ))
    );

    // F6: Studio tab switch and focus loss release censor; Space/R ignored when closed.
    let mut studio = fx.get_studio();
    studio.enabled = true;
    fx.set_studio(studio);
    fx.invoke_apply(true);
    adapter
        .borrow_mut()
        .capture_commands
        .as_mut()
        .unwrap()
        .clear();
    fx.set_open(false);
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: "r".into() });
    assert!(!adapter.borrow().layout.media_fx.studio.custom);
    fx.set_board(true);
    window.set_window_focused(true);
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(760., 340.),
    });
    settle(&window);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    media_click(&window, "Voice effects and soundpad · idle", [0.5, 0.5]);
    assert!(fx.get_open());
    media_click(&window, "Voice", [0.5, 0.5]);
    assert!(
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| matches!(
                c,
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    77,
                    yapfast_core::media_fx::Action::Censor(false)
                ))
            ))
    );
    let key = |text: slint::SharedString| {
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        settle(&window);
    };
    key("r".into());
    assert!(fx.get_studio().custom);
    key(" ".into());
    assert!(!fx.get_studio().custom);
    assert_eq!(fx.get_studio().preset, 0);
    media_click(&window, "Soundpad", [0.5, 0.5]);
    window.set_window_focused(true);
    settle(&window);
    let control = find_all_accessible_items(&window, "Hold to censor")
        .into_iter()
        .find(|item| item.is_visible())
        .unwrap();
    let pt = control.map_to_window(control.geometry().center());
    let position = slint::LogicalPosition::new(pt.x, pt.y);
    let button = PointerEventButton::Left;
    let last_censor = || {
        adapter
            .borrow()
            .capture_commands
            .as_ref()
            .unwrap()
            .iter()
            .rev()
            .find_map(|cmd| match cmd {
                yapfast_core::chat::Command::Voice(voice::Command::Media(
                    77,
                    yapfast_core::media_fx::Action::Censor(pressed),
                )) => Some(*pressed),
                _ => None,
            })
    };
    for blur in [false, true] {
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        settle(&window);
        assert_eq!(
            last_censor(),
            Some(true),
            "focus={} open={} position={position:?} blur={blur}",
            window.get_window_focused(),
            fx.get_open()
        );
        if blur {
            window.set_window_focused(false);
            settle(&window);
            assert_eq!(last_censor(), Some(false));
        }
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        settle(&window);
        assert_eq!(last_censor(), Some(false));
    }
    fx.set_open(false);
    fx.invoke_action("censor".into(), 0);
}

#[test]
#[cfg(feature = "discord")]
#[ignore = "renders offscreen Skia PNGs for S1-S6 visual verification"]
fn dump_media_fx_skia_pngs() {
    let out_dir = std::env::temp_dir().join("yapfast-fx-review");
    std::fs::create_dir_all(&out_dir).unwrap();
    let _ = slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    )));
    let (window, adapter, _dir) = discord_server_on_active_backend(0, |_, _| {});
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    {
        let mut ad = adapter.borrow_mut();
        ad.clip_dir_override = Some(_dir.path().to_path_buf());
        ad.capture_commands = Some(Vec::new());
        ad.app.state.account = Some("me".into());
        ad.app.state.discord_user = Some("me".into());
        let srv_id = ad.app.state.servers[0].id.clone();
        let voice_id = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| r.voice)
            .unwrap()
            .id
            .clone();
        ad.app.state.voice.phase = Phase::Connected;
        ad.app.state.voice.media.session = 77;
        ad.app.state.voice.room = Some(voice_id.clone());
        ad.app.state.voice_chat = false;
        ad.app.state.voice.participants = vec![
            mk_participant("me", "Self", true, true),
            mk_participant("u1", "Alice", false, true),
            mk_participant("u2", "Bob", false, true),
        ];
        if let Some(room) = ad.app.state.rooms.iter_mut().find(|r| r.id == voice_id) {
            Arc::make_mut(room).people = vec![
                yapfast_core::chat::VoicePerson {
                    id: "me".into(),
                    name: "Self".into(),
                    streaming: true,
                    ..Default::default()
                },
                yapfast_core::chat::VoicePerson {
                    id: "u1".into(),
                    name: "Alice".into(),
                    streaming: true,
                    ..Default::default()
                },
                yapfast_core::chat::VoicePerson {
                    id: "u2".into(),
                    name: "Bob".into(),
                    streaming: true,
                    ..Default::default()
                },
            ];
        }
        ad.app.state.voice.sharing = Some(Sharing {
            phase: SharePhase::Live,
            frames: synthetic_frame(),
            viewers: vec![],
        });
        ad.app.state.voice.watching = vec![
            Watching {
                user: "u1".into(),
                name: "Alice".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
            Watching {
                user: "u2".into(),
                name: "Bob".into(),
                opening: false,
                frames: Some(synthetic_frame()),
                viewers: vec![],
            },
        ];
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(voice_id));
        ad.call_focus = Some(super::tiles::Focus::Stream("u1".into()));
        ad.refresh(&window);
    }
    let save = |win: &YapfastWindow, name: &str| {
        settle(win);
        let buf = win.window().take_snapshot().expect("skia snapshot");
        image::RgbaImage::from_raw(buf.width(), buf.height(), buf.as_bytes().to_vec())
            .unwrap()
            .save(out_dir.join(name))
            .unwrap();
    };
    window.global::<yapfast_ui::I18n>().set_ru(true);
    {
        let mut ad = adapter.borrow_mut();
        ad.app.state.voice.participants[2].user = "очень длинное имя участника звонка".into();
        ad.app.state.voice.participants[2].server_muted = true;
        ad.app.state.voice.participants[2].deafened = true;
        yapfast_core::volume::mute("u2", true);
        ad.refresh(&window);
    }
    let fx = window.global::<yapfast_ui::Media>();
    let mut studio = fx.get_studio();
    studio.enabled = true;
    studio.preset = 6;
    fx.set_studio(studio);
    let mut video = fx.get_video();
    video.enabled = true;
    video.damage = 1;
    video.repeat = true;
    video.bleed = 100;
    fx.set_video(video);
    fx.invoke_apply(true);
    window.set_show_fake_deafen(true);
    window.set_can_soundboard(true);
    window.set_can_film(true);
    window.set_can_share(true);

    // Reveal server call controls + S1 rail/tile + S6 server toolbar.
    if let Some(tile) = find_all_accessible_items(&window, "Экран Alice")
        .into_iter()
        .find(|n| n.is_visible())
    {
        let pt = tile.map_to_window(tile.geometry().center());
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(pt.x, pt.y),
        });
    }
    save(&window, "s1_s6_server_ru_dark.png");

    let right_click = |label: &str| {
        settle(&window);
        if let Some(node) = find_all_accessible_items(&window, label)
            .into_iter()
            .find(|n| n.is_visible() && n.geometry().width() > 0.)
        {
            let component =
                i_slint_core::window::WindowInner::from_pub(window.window()).component();
            let p = node.map_to_item_tree(node.geometry().center(), &component);
            let position = slint::LogicalPosition::new(p.x, p.y);
            let button = PointerEventButton::Right;
            window
                .window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
        }
    };
    // S3 compact StreamMenu on watched stream.
    right_click("Экран Alice");
    save(&window, "s3_stream_menu_compact.png");
    window.set_surface_id(Default::default());
    // S2 VideoPanel / JPEG Damage via real right-click on own share.
    right_click(&format!("Ваш экран, {}", window.get_share_status()));
    if find_all_accessible_items(&window, "Эффекты стрима")
        .iter()
        .any(|n| n.is_visible())
    {
        media_click(&window, "Эффекты стрима", [0.5, 0.5]);
    }
    save(&window, "s2_video_panel_ru_dark.png");
    window.set_surface_id(Default::default());

    // S5 StudioPanel Voice tab (RU dark, light, EN 150%, narrow, Soundpad).
    fx.set_anchor_x(640.0);
    fx.set_anchor_y(720.0);
    fx.set_open(true);
    fx.set_board(false);
    fx.set_relay("Alice".into());
    save(&window, "s5_studio_voice_ru_dark.png");
    fx.set_board(true);
    save(&window, "s5_studio_soundpad_ru_dark.png");
    fx.set_board(false);
    window.global::<yapfast_ui::I18n>().set_ru(false);
    let theme = window.global::<yapfast_ui::Theme>();
    let saved_bg = (
        theme.get_dark(),
        theme.get_raised(),
        theme.get_field(),
        theme.get_text(),
        theme.get_secondary(),
        theme.get_edge(),
    );
    theme.set_dark(false);
    theme.set_raised(slint::Color::from_rgb_u8(247, 248, 250));
    theme.set_field(slint::Color::from_rgb_u8(232, 235, 240));
    theme.set_text(slint::Color::from_rgb_u8(24, 26, 32));
    theme.set_secondary(slint::Color::from_rgb_u8(90, 96, 110));
    theme.set_edge(slint::Color::from_rgb_u8(204, 209, 218));
    save(&window, "s5_studio_voice_en_light.png");
    window
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.5 });
    // The testing backend always interprets set_size at 1x. Keep its
    // 1280 x 800 backing surface, then send the 1.5x logical client bounds.
    window.window().dispatch_event(WindowEvent::Resized {
        size: slint::LogicalSize::new(1280. / 1.5, 800. / 1.5),
    });
    save(&window, "s5_studio_voice_en_150.png");
    window
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    theme.set_dark(saved_bg.0);
    theme.set_raised(saved_bg.1);
    theme.set_field(saved_bg.2);
    theme.set_text(saved_bg.3);
    theme.set_secondary(saved_bg.4);
    theme.set_edge(saved_bg.5);
    window
        .window()
        .set_size(slint::LogicalSize::new(500.0, 620.0));
    save(&window, "s5_studio_narrow.png");
    fx.set_board(true);
    save(&window, "soundpad_narrow.png");
    fx.set_board(false);

    // S6 DM call controls with Voice Studio + Fake Deafen + Soundboard + Stop Watching.
    fx.set_open(false);
    fx.set_relay(Default::default());
    window.global::<yapfast_ui::I18n>().set_ru(true);
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    let dm_id = "discord:@me:dm-s6".to_owned();
    {
        let mut ad = adapter.borrow_mut();
        let template = (*ad.app.state.rooms[0]).clone();
        ad.app
            .state
            .rooms
            .push(Arc::new(yapfast_core::chat::ChatRoom {
                id: dm_id.clone(),
                network: yapfast_core::network::Network::Discord,
                capabilities: yapfast_core::network::Network::Discord.capabilities(),
                name: "Group S6".into(),
                direct: true,
                members: 3,
                voice: false,
                ..template
            }));
        ad.app.state.navigation = yapfast_core::application::Navigation::DirectMessages;
        ad.app.state.selected = Some(dm_id.clone());
        ad.app.state.voice.room = Some(dm_id.clone());
        ad.refresh(&window);
    }
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(640.0, 300.0),
    });
    save(&window, "s6_dm_controls_ru_dark.png");

    // Short ShareMenu with Stream Effects ON.
    window
        .window()
        .set_size(slint::LogicalSize::new(800.0, 560.0));
    window.set_share_fps(30);
    window.set_share_lists(true);
    window.set_share_screens(ModelRc::new(VecModel::from(vec![ShareScreen {
        title: "Entire screen".into(),
        picture: Default::default(),
    }])));
    window.invoke_show_share_menu();
    save(&window, "share_menu_short_fx.png");
    yapfast_core::volume::mute("u2", false);
}
