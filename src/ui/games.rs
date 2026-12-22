//! The game the Discord account shares: the switch for sharing it, the
//! games this device names itself, and how long the game shown has run.

use super::*;
#[cfg(feature = "discord")]
use yapfast_core::yapfast_discord;

pub(super) fn bind(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_preferred_music_player_chosen(move |idx| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let pref = music_player_from_index(idx);
            let mut ad = state.borrow_mut();
            ad.layout.preferred_music_player = pref.clone();
            ad.activity_manager.set_preferred_music_player(pref.clone());
            #[cfg(windows)]
            if let Some(controller) = ad.media_controller.as_ref() {
                controller.set_preferred_player(pref);
            }
            ad.write_layout_soon();
            refresh_game_activity(&mut ad, &window);
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_keep_music_while_paused_toggled(move |on| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut ad = state.borrow_mut();
            ad.layout.keep_music_while_paused = Some(on);
            ad.activity_manager.set_keep_music_while_paused(on);
            ad.write_layout_soon();
            #[cfg(feature = "discord")]
            publish_music_playback(&mut ad);
            refresh_game_activity(&mut ad, &window);
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_compact_music_dock_toggled(move |on| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let mut ad = state.borrow_mut();
            ad.layout.compact_music_dock = on;
            ad.write_layout_soon();
            window.set_compact_music_dock(on);
            sync_media_player(&mut ad, &window);
        });
    }
    {
        let state = adapter.clone();
        let weak = window.as_weak();
        window.on_refresh_music_diagnostics(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let ad = state.borrow();
            #[cfg(feature = "discord")]
            {
                let mut text = format_transition_diagnostics(&ad.activity_manager.last_transition);
                if let Some(ctrl) = ad.media_controller.as_ref() {
                    use yapfast_core::activity::windows_smtc::SmtcDiagnostic;
                    let smtc = match ctrl.diagnostic() {
                        SmtcDiagnostic::NoSessions => super::i18n::tr(
                            "SMTC: no active media sessions.",
                            "SMTC: нет активных медиа-сессий.",
                        )
                        .to_owned(),
                        SmtcDiagnostic::AllInactiveOrVideo => super::i18n::tr(
                            "SMTC: sessions are paused/inactive or classified as video.",
                            "SMTC: сессии неактивны или определены как видео.",
                        )
                        .to_owned(),
                        SmtcDiagnostic::UntrustedSource { kind } => {
                            if super::i18n::is_ru() {
                                format!("SMTC: источник не доверен ({kind}).")
                            } else {
                                format!("SMTC: source untrusted ({kind}).")
                            }
                        }
                        SmtcDiagnostic::Selected { source } => {
                            if super::i18n::is_ru() {
                                format!("SMTC: выбран {source}.")
                            } else {
                                format!("SMTC: selected {source}.")
                            }
                        }
                    };
                    text = format!("{smtc}\n{text}");
                }
                window.set_music_transition_diag(text.into());
            }
            #[cfg(not(feature = "discord"))]
            {
                let _ = &ad;
                window.set_music_transition_diag(SharedString::default());
            }
        });
    }
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_show_game_toggled(move |shown| {
        if let Some(window) = weak.upgrade() {
            let mut ad = state.borrow_mut();
            ad.activity_manager.set_global_sharing(shown);
            window.set_show_game(shown);
            if ad.app.state.discord_user.is_some() {
                ad.action(&window, Action::ShowGame(shown));
            }
            refresh_game_activity(&mut ad, &window);
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_game_duration_due(move || {
        if let Some(window) = weak.upgrade() {
            let started = state
                .borrow()
                .app
                .state
                .discord_playing
                .as_ref()
                .and_then(|playing| playing.started_ms);
            window.set_game_activity_duration(
                started
                    .map(|started| played_for(now_ms().saturating_sub(started)))
                    .unwrap_or_default()
                    .into(),
            );
        }
    });
    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_toggle_app_activity(move |id, enabled| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            if id.as_str() == yapfast_core::activity::CUSTOM_ACTIVITY_ID {
                adapter.layout.custom_activity.enabled = enabled;
                if enabled
                    && adapter.layout.custom_activity.show_elapsed
                    && adapter.layout.custom_activity.started_ms.is_none()
                {
                    adapter.layout.custom_activity.started_ms = Some(now_ms());
                }
                let custom = adapter
                    .layout
                    .custom_activity_plugin
                    .then(|| adapter.layout.custom_activity.clone());
                adapter.activity_manager.set_custom_activity(custom);
                window.set_custom_activity_enabled(enabled);
                changed(&mut adapter, Some(window));
                return;
            }
            let identity = adapter
                .activity_manager
                .rule_for(&id)
                .map_or_else(|| id.to_string(), |rule| rule.executable.clone());
            let key = identity.to_lowercase();
            let priority = adapter
                .activity_manager
                .rules
                .get(&key)
                .map(|r| r.priority)
                .unwrap_or(0);
            let custom = adapter
                .activity_manager
                .rules
                .get(&key)
                .and_then(|r| r.custom_name.clone());
            adapter
                .activity_manager
                .set_rule(&identity, enabled, priority, custom.clone());
            if let Some(rule) = adapter
                .layout
                .game_activity_rules
                .iter_mut()
                .find(|r| r.executable.to_lowercase() == key)
            {
                rule.enabled = enabled;
            } else {
                adapter
                    .layout
                    .game_activity_rules
                    .push(yapfast_core::activity::GameActivityRule {
                        executable: identity,
                        name: custom.unwrap_or_else(|| id.to_string()),
                        enabled,
                        priority,
                        custom_name: None,
                    });
            }
            tracing::debug!(target: "yapfast_media", enabled, "per-app activity rule changed");
            changed(&mut adapter, Some(window));
        }
    });

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_reorder_activity(move |from, to| {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
            return;
        };
        let mut adapter = state.borrow_mut();
        let visible = visible_priority_ids(&adapter);
        if from >= visible.len() || to >= visible.len() || from == to {
            return;
        }
        let order = adapter.activity_manager.move_priority(from, to, &visible);
        adapter.layout.activity_priority_order = order;
        adapter.layout.preferred_activity_id = None;
        adapter.layout.write(&adapter.root);
        adapter.layout.apply_custom_games(&window);
        refresh_game_activity(&mut adapter, &window);
        adapter.refresh_own_activity(&window);
    });

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_remove_app_activity(move |id| {
        if let Some(window) = weak.upgrade() {
            if id.as_str() == yapfast_core::activity::CUSTOM_ACTIVITY_ID {
                return;
            }
            let mut adapter = state.borrow_mut();
            let key = id.to_lowercase();
            adapter.activity_manager.remove_app(&key);
            adapter
                .layout
                .game_activity_rules
                .retain(|r| r.executable.to_lowercase() != key);
            adapter
                .layout
                .game_executables
                .retain(|(exe, _)| exe.to_lowercase() != key);
            adapter
                .layout
                .activity_priority_order
                .retain(|entry| entry != &key);
            if adapter.layout.preferred_activity_id.as_deref() == Some(&key) {
                adapter.layout.preferred_activity_id = None;
            }
            changed(&mut adapter, Some(window));
        }
    });

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_save_custom_activity(
        move |enabled,
              kind,
              name,
              details,
              state_text,
              large_image,
              large_text,
              small_image,
              small_text,
              stream_url,
              show_elapsed| {
            let valid_short = |text: &str, max: usize| {
                text.chars().count() <= max && !text.chars().any(char::is_control)
            };
            let (name, details, state_text) = (name.trim(), details.trim(), state_text.trim());
            let (large_image, large_text) = (large_image.trim(), large_text.trim());
            let (small_image, small_text) = (small_image.trim(), small_text.trim());
            let stream_url = stream_url.trim();
            let kind = yapfast_core::activity::CustomActivityKind::from_index(kind);
            if name.is_empty()
                || !valid_short(name, 128)
                || !valid_short(details, 128)
                || !valid_short(state_text, 128)
                || !valid_short(large_text, 128)
                || !valid_short(small_text, 128)
                || !valid_short(large_image, 256)
                || !valid_short(small_image, 256)
                || (kind == yapfast_core::activity::CustomActivityKind::Streaming
                    && !stream_url.is_empty()
                    && (!stream_url.starts_with("https://") || !valid_short(stream_url, 512)))
            {
                return false;
            }
            let mut adapter = state.borrow_mut();
            let prev = &adapter.layout.custom_activity;
            let started_ms = if enabled && show_elapsed {
                if prev.enabled && prev.show_elapsed {
                    prev.started_ms.or_else(|| Some(now_ms()))
                } else {
                    Some(now_ms())
                }
            } else {
                None
            };
            adapter.layout.custom_activity = yapfast_core::activity::CustomActivity {
                enabled,
                kind,
                name: name.to_owned(),
                details: details.to_owned(),
                state: state_text.to_owned(),
                large_image: large_image.to_owned(),
                large_text: large_text.to_owned(),
                small_image: small_image.to_owned(),
                small_text: small_text.to_owned(),
                stream_url: stream_url.to_owned(),
                show_elapsed,
                started_ms,
            };
            let active_custom = adapter
                .layout
                .custom_activity_plugin
                .then(|| adapter.layout.custom_activity.clone());
            adapter.activity_manager.set_custom_activity(active_custom);
            if let Some(window) = weak.upgrade() {
                adapter.layout.apply_custom_activity(&window);
                changed(&mut adapter, Some(window));
            } else {
                adapter.layout.write(&adapter.root);
            }
            true
        },
    );

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_clear_custom_activity(move || {
        let mut adapter = state.borrow_mut();
        adapter.layout.custom_activity = yapfast_core::activity::CustomActivity::default();
        let active_custom = adapter
            .layout
            .custom_activity_plugin
            .then(|| adapter.layout.custom_activity.clone());
        adapter.activity_manager.set_custom_activity(active_custom);
        if let Some(window) = weak.upgrade() {
            adapter.layout.apply_custom_activity(&window);
            changed(&mut adapter, Some(window));
        } else {
            adapter.layout.write(&adapter.root);
        }
    });

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_select_simulated_scenario(move |index| {
        if let Some(window) = weak.upgrade() {
            let mut adapter = state.borrow_mut();
            let scenario = if index <= 0 {
                None
            } else {
                yapfast_core::activity::SimulatedScenario::from_index(index)
            };
            adapter.layout.active_simulated_scenario = scenario.map(|s| s as i32);
            adapter.activity_manager.set_simulated_scenario(scenario);
            adapter.layout.write(&adapter.root);
            refresh_game_activity(&mut adapter, &window);
        }
    });

    let state = adapter.clone();
    let weak = window.as_weak();
    window.on_refresh_game_activity(move || {
        if let Some(window) = weak.upgrade() {
            refresh_game_activity(&mut state.borrow_mut(), &window);
        }
    });

    let weak = window.as_weak();
    let media = window.global::<yapfast_ui::MediaPlayer>();
    media.on_format_position(|position| {
        yapfast_core::activity::windows_smtc::format_media_time(position.max(0) as u64).into()
    });
    let state = adapter.clone();
    let collapse_weak = weak.clone();
    media.on_toggle_collapsed(move || {
        let Some(window) = collapse_weak.upgrade() else {
            return;
        };
        let mut ad = state.borrow_mut();
        let next = !ad.layout.media_dock_collapsed;
        ad.layout.media_dock_collapsed = next;
        ad.write_layout_soon();
        window
            .global::<yapfast_ui::MediaPlayer>()
            .set_collapsed(next);
        if !next {
            sync_media_player(&mut ad, &window);
        }
    });
    let state = adapter.clone();
    media.on_prev(move || {
        use yapfast_core::activity::windows_smtc::SmtcCommand;
        let mut ad = state.borrow_mut();
        let Some((can_prev, session_gen)) = ad
            .activity_manager
            .raw_media()
            .map(|t| (t.can_previous, t.observation.session_gen))
        else {
            return;
        };
        if !can_prev {
            return;
        }
        if ad.media_controller.as_ref().is_some_and(|controller| {
            controller.send_for_session(session_gen, SmtcCommand::Previous)
        }) {
            ad.activity_manager
                .last_transition
                .begin(std::time::Instant::now(), true);
        }
    });
    let state = adapter.clone();
    media.on_toggle(move || {
        use yapfast_core::activity::windows_smtc::SmtcCommand;
        let ad = state.borrow();
        let Some((can_toggle, session_gen)) = ad.activity_manager.raw_media().map(|t| {
            let can = if t.is_playing {
                t.can_pause
            } else {
                t.can_play
            };
            (can, t.observation.session_gen)
        }) else {
            return;
        };
        if !can_toggle {
            return;
        }
        if let Some(controller) = ad.media_controller.as_ref() {
            controller.send_for_session(session_gen, SmtcCommand::TogglePlayPause);
        }
    });
    let state = adapter.clone();
    media.on_next(move || {
        use yapfast_core::activity::windows_smtc::SmtcCommand;
        let mut ad = state.borrow_mut();
        let Some((can_next, session_gen)) = ad
            .activity_manager
            .raw_media()
            .map(|t| (t.can_next, t.observation.session_gen))
        else {
            return;
        };
        if !can_next {
            return;
        }
        if ad
            .media_controller
            .as_ref()
            .is_some_and(|controller| controller.send_for_session(session_gen, SmtcCommand::Next))
        {
            ad.activity_manager
                .last_transition
                .begin(std::time::Instant::now(), true);
        }
    });
    let state = adapter.clone();
    let shuffle_weak = weak.clone();
    media.on_toggle_shuffle(move || {
        use yapfast_core::activity::windows_smtc::SmtcCommand;
        let Some(window) = shuffle_weak.upgrade() else {
            return;
        };
        let mut ad = state.borrow_mut();
        let Some((can_shuffle, session_gen)) = ad
            .activity_manager
            .raw_media()
            .map(|t| (t.can_shuffle, t.observation.session_gen))
        else {
            return;
        };
        if !can_shuffle {
            return;
        }
        let prev = window.global::<yapfast_ui::MediaPlayer>().get_shuffle();
        let next = !prev;
        let sent = ad
            .media_controller
            .as_ref()
            .is_some_and(|c| c.send_for_session(session_gen, SmtcCommand::SetShuffle(next)));
        if sent {
            if let Some(track) = ad.activity_manager.active_media.as_mut() {
                track.shuffle = next;
            }
            window.global::<yapfast_ui::MediaPlayer>().set_shuffle(next);
        }
    });
    let state = adapter.clone();
    let repeat_weak = weak.clone();
    media.on_cycle_repeat(move || {
        use yapfast_core::activity::{RepeatMode, windows_smtc::SmtcCommand};
        let Some(window) = repeat_weak.upgrade() else {
            return;
        };
        let mut ad = state.borrow_mut();
        let Some((can_repeat, session_gen)) = ad
            .activity_manager
            .raw_media()
            .map(|t| (t.can_repeat, t.observation.session_gen))
        else {
            return;
        };
        if !can_repeat {
            return;
        }
        let current =
            RepeatMode::from_i32(window.global::<yapfast_ui::MediaPlayer>().get_repeat_mode());
        let next = current.next();
        let sent = ad
            .media_controller
            .as_ref()
            .is_some_and(|c| c.send_for_session(session_gen, SmtcCommand::SetRepeat(next)));
        if sent {
            if let Some(track) = ad.activity_manager.active_media.as_mut() {
                track.repeat_mode = next;
            }
            window
                .global::<yapfast_ui::MediaPlayer>()
                .set_repeat_mode(next.as_i32());
        }
    });
    let state = adapter.clone();
    let seek_weak = weak.clone();
    media.on_seek(move |ratio| {
        use yapfast_core::activity::windows_smtc::{PendingMediaSeek, seek_position_ms};
        let Some(window) = seek_weak.upgrade() else {
            return;
        };
        let mut ad = state.borrow_mut();
        let Some(track) = ad.activity_manager.raw_media() else {
            return;
        };
        if !track.can_seek {
            return;
        }
        let Some(target) = seek_position_ms(track.duration_ms, ratio) else {
            return;
        };
        if ad.activity_manager.active_scenario.is_some() {
            ad.activity_manager.seek_media(target, now_ms());
            sync_media_player(&mut ad, &window);
            ad.refresh_own_activity(&window);
            return;
        }
        let id = ad.media_seek_id.wrapping_add(1);
        let pending = PendingMediaSeek::new(id, target, track, ad.pending_media_seek);
        ad.media_seek_id = id;
        ad.pending_media_seek = Some(pending);
        ad.activity_manager.seek_media(target, now_ms());
        // The slider and the local profile do not wait for the transport or presence.
        sync_media_player(&mut ad, &window);
        ad.refresh_own_activity(&window);
        if ad.media_seek_coalesce.running() {
            ad.media_seek_deferred = true;
        } else {
            deliver_seek(&mut ad, &window);
            let adapter = Rc::downgrade(&state);
            let weak = window.as_weak();
            ad.media_seek_coalesce.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(120),
                move || {
                    if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade()) {
                        let mut ad = adapter.borrow_mut();
                        if std::mem::take(&mut ad.media_seek_deferred) {
                            deliver_seek(&mut ad, &window);
                        }
                    }
                },
            );
        }
        if ad.pending_media_seek.is_some() {
            let adapter = Rc::downgrade(&state);
            let weak = window.as_weak();
            // Only silent players need this watchdog. An explicit rejection is immediate.
            ad.media_seek_due.start(
                slint::TimerMode::SingleShot,
                Duration::from_secs(5),
                move || {
                    if let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade()) {
                        let mut ad = adapter.borrow_mut();
                        if ad.pending_media_seek.is_some_and(|s| s.id == id) {
                            restore_seek(&mut ad, &window);
                        }
                    }
                },
            );
        }
    });
    let state = adapter.clone();
    let tick_weak = weak.clone();
    media.on_tick(move || {
        if let Some(window) = tick_weak.upgrade() {
            sync_media_player(&mut state.borrow_mut(), &window);
        }
    });

    #[cfg(all(windows, not(test)))]
    {
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        let started = {
            let mut ad = adapter.borrow_mut();
            let ad = &mut *ad;
            ensure_listener_once(&mut ad.media_listener, &mut ad.media_controller, || {
                yapfast_core::activity::windows_smtc::winrt::WindowsSmtcListener::start(tx)
            })
        };
        match started {
            Ok(true) => {
                {
                    let ad = adapter.borrow();
                    if let Some(controller) = ad.media_controller.as_ref() {
                        controller.set_preferred_player(ad.layout.preferred_music_player.clone());
                    }
                }
                let weak_adapter = Rc::downgrade(adapter);
                if let Ok(handle) = slint::spawn_local(async move {
                    while rx.changed().await.is_ok() {
                        let track = rx.borrow_and_update().clone();
                        let Some(adapter_rc) = weak_adapter.upgrade() else {
                            break;
                        };
                        let mut ad = adapter_rc.borrow_mut();
                        if let Some(window) = ad.window.upgrade() {
                            apply_media_update(&mut ad, &window, track);
                        } else {
                            apply_media_update_headless(&mut ad, track);
                        }
                    }
                }) {
                    adapter.borrow_mut().media_task = Some(handle);
                }
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(%error, "Windows SMTC media detection unavailable");
            }
        }
    }

    refresh_game_activity(&mut adapter.borrow_mut(), window);
}

#[cfg_attr(not(feature = "discord"), allow(clippy::needless_lifetimes))]
fn player_source<'a>(
    track: &'a yapfast_core::activity::MediaTrack,
    #[cfg(feature = "discord")] rpc: Option<&'a yapfast_core::chat::Activity>,
) -> Option<&'a str> {
    use yapfast_core::activity::windows_smtc::is_trusted_music_source;

    if let Some(source) = track
        .source
        .as_deref()
        .filter(|source| is_trusted_music_source(source))
    {
        return Some(source);
    }

    #[cfg(feature = "discord")]
    if let Some(rpc) = rpc.filter(|rpc| rpc.eligible_for_own_presence()) {
        // Match the metadata before borrowing the source name from the RPC.
        if music_playback(track, 0).matches(rpc) {
            return Some(rpc.name.as_ref());
        }
    }

    None
}

/// Synchronizes the music-only dock with the selected desktop session,
/// converting track artwork only when the underlying `Arc<Picture>` pointer changes.
pub(super) fn sync_media_player(adapter: &mut Adapter, window: &YapfastWindow) {
    use yapfast_core::activity::windows_smtc::format_media_time;
    let media = window.global::<yapfast_ui::MediaPlayer>();
    let style = window.global::<yapfast_ui::ThemeStyle>();
    let dock_enabled = style.get_spotify_dock()
        || style.get_tui_chrome()
        || style.get_midnight_player()
        || adapter.layout.compact_music_dock;
    let selected = dock_enabled
        .then(|| adapter.activity_manager.raw_media())
        .flatten()
        .and_then(|track| {
            player_source(
                track,
                #[cfg(feature = "discord")]
                adapter
                    .app
                    .state
                    .discord_playing
                    .as_ref()
                    .and_then(|playing| playing.activity.as_deref()),
            )
            .map(|source| (track, source))
        });
    let Some((track, source)) = selected else {
        if media.get_has_track() {
            media.set_has_track(false);
            media.set_title(SharedString::default());
            media.set_artist(SharedString::default());
            media.set_source(SharedString::default());
            media.set_album(SharedString::default());
            media.set_playing(false);
            media.set_shuffle(false);
            media.set_repeat_mode(0);
            media.set_can_play_pause(false);
            media.set_can_play(false);
            media.set_can_pause(false);
            media.set_can_previous(false);
            media.set_can_next(false);
            media.set_can_seek(false);
            media.set_can_shuffle(false);
            media.set_can_repeat(false);
            media.set_duration_ms(0);
            media.set_position_ms(0);
            media.set_elapsed_text("0:00".into());
            media.set_duration_text("0:00".into());
            media.set_progress(0.0);
        }
        if adapter.media_cover_source.take().is_some() {
            media.set_cover(Default::default());
        }
        return;
    };
    let now = now_ms();
    let live_pos = if track.is_playing {
        let elapsed = track
            .position_updated_ms
            .map_or(0, |updated| now.saturating_sub(updated));
        track
            .position_ms
            .saturating_add(elapsed)
            .min(track.duration_ms.max(track.position_ms))
    } else {
        track.position_ms
    };
    let duration_ms = track.duration_ms;
    let progress = if duration_ms > 0 {
        (live_pos as f32 / duration_ms as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let duration_i32 = i32::try_from(duration_ms).unwrap_or(i32::MAX);
    let pos_i32 = i32::try_from(live_pos).unwrap_or(i32::MAX);
    let elapsed_text = format_media_time(live_pos);
    let duration_text = format_media_time(duration_ms);
    if !media.get_has_track() {
        media.set_has_track(true);
    }
    if media.get_title().as_str() != track.title {
        media.set_title(track.title.as_str().into());
    }
    if media.get_artist().as_str() != track.artist {
        media.set_artist(track.artist.as_str().into());
    }
    if media.get_source().as_str() != source {
        media.set_source(source.into());
    }
    if media.get_album().as_str() != track.album {
        media.set_album(track.album.as_str().into());
    }
    if media.get_playing() != track.is_playing {
        media.set_playing(track.is_playing);
    }
    if media.get_shuffle() != track.shuffle {
        media.set_shuffle(track.shuffle);
    }
    let repeat_mode = track.repeat_mode.as_i32();
    if media.get_repeat_mode() != repeat_mode {
        media.set_repeat_mode(repeat_mode);
    }
    if media.get_can_play_pause() != track.can_play_pause {
        media.set_can_play_pause(track.can_play_pause);
    }
    if media.get_can_play() != track.can_play {
        media.set_can_play(track.can_play);
    }
    if media.get_can_pause() != track.can_pause {
        media.set_can_pause(track.can_pause);
    }
    if media.get_can_previous() != track.can_previous {
        media.set_can_previous(track.can_previous);
    }
    if media.get_can_next() != track.can_next {
        media.set_can_next(track.can_next);
    }
    let can_seek = track.can_seek && duration_ms > 0;
    if media.get_can_seek() != can_seek {
        media.set_can_seek(can_seek);
    }
    if media.get_can_shuffle() != track.can_shuffle {
        media.set_can_shuffle(track.can_shuffle);
    }
    if media.get_can_repeat() != track.can_repeat {
        media.set_can_repeat(track.can_repeat);
    }
    if media.get_collapsed() != adapter.layout.media_dock_collapsed {
        media.set_collapsed(adapter.layout.media_dock_collapsed);
    }
    if media.get_duration_ms() != duration_i32 {
        media.set_duration_ms(duration_i32);
    }
    if media.get_position_ms() != pos_i32 {
        media.set_position_ms(pos_i32);
    }
    if media.get_elapsed_text().as_str() != elapsed_text {
        media.set_elapsed_text(elapsed_text.into());
    }
    if media.get_duration_text().as_str() != duration_text {
        media.set_duration_text(duration_text.into());
    }
    if media.get_progress() != progress {
        media.set_progress(progress);
    }
    let same_cover = match (&adapter.media_cover_source, &track.thumbnail) {
        (None, None) => true,
        (Some(prev), Some(curr)) => prev.ptr_eq(&Arc::downgrade(curr)),
        _ => false,
    };
    if !same_cover {
        adapter.media_cover_source = track.thumbnail.as_ref().map(Arc::downgrade);
        let cover = track
            .thumbnail
            .as_deref()
            .map(super::pictures::picture)
            .unwrap_or_default();
        media.set_cover(cover);
    }
}

fn restore_seek(adapter: &mut Adapter, window: &YapfastWindow) {
    if let Some(seek) = adapter.pending_media_seek.take()
        && let Some(track) = adapter.activity_manager.active_media.as_mut()
    {
        seek.restore(track);
        adapter.media_seek_deferred = false;
        refresh_game_activity(adapter, window);
        adapter.refresh_own_activity(window);
    }
}

fn deliver_seek(adapter: &mut Adapter, window: &YapfastWindow) {
    use yapfast_core::activity::windows_smtc::SmtcCommand;
    let (Some(seek), Some(track)) = (
        adapter.pending_media_seek,
        adapter.activity_manager.active_media.as_ref(),
    ) else {
        return;
    };
    let command = SmtcCommand::Seek {
        generation: track.observation.generation,
        id: seek.id,
        position_ms: seek.target,
    };
    if !adapter
        .media_controller
        .as_ref()
        .is_some_and(|c| c.send_for_session(track.observation.session_gen, command))
    {
        restore_seek(adapter, window);
        return;
    }
    #[cfg(feature = "discord")]
    publish_music_playback(adapter);
}

#[cfg(any(windows, test))]
fn compatible_media_source(old: Option<&str>, new: Option<&str>) -> bool {
    use yapfast_core::activity::windows_smtc::is_trusted_music_source;
    old == new
        || matches!(
            (old, new),
            (Some("WebView2"), Some(source)) | (Some(source), Some("WebView2"))
                if is_trusted_music_source(source)
        )
}

#[cfg(any(windows, test))]
fn same_media(
    old: &yapfast_core::activity::MediaTrack,
    new: &yapfast_core::activity::MediaTrack,
) -> bool {
    old.observation.generation == new.observation.generation
        && compatible_media_source(old.source.as_deref(), new.source.as_deref())
        && (&old.title, &old.artist, &old.album) == (&new.title, &new.artist, &new.album)
}

/// Refreshes detected applications list, active scenario, and Rich Presence preview.
#[cfg(any(windows, test))]
pub(super) fn apply_media_update(
    adapter: &mut Adapter,
    window: &YapfastWindow,
    mut track: Option<yapfast_core::activity::MediaTrack>,
) {
    let now = now_ms();
    let mono_now = std::time::Instant::now();
    let old = adapter.activity_manager.active_media.as_ref();
    let same_track = old
        .zip(track.as_ref())
        .is_some_and(|(old, new)| same_media(old, new));
    if !same_track {
        if let Some(track) = track.as_ref() {
            let observed = &track.observation;
            let recent_cmd = adapter
                .activity_manager
                .last_transition
                .started_at
                .is_some_and(|at| {
                    adapter
                        .activity_manager
                        .last_transition
                        .command_ms
                        .is_some()
                        && adapter
                            .activity_manager
                            .last_transition
                            .smtc_metadata_ms
                            .is_none()
                        && mono_now.saturating_duration_since(at) < Duration::from_secs(3)
                });
            if !recent_cmd {
                adapter
                    .activity_manager
                    .last_transition
                    .begin(observed.requested.unwrap_or(mono_now), false);
            }
            if let Some(at) = observed.metadata {
                adapter
                    .activity_manager
                    .last_transition
                    .mark_smtc_metadata(at);
            }
            if let Some(at) = observed.thumbnail_request {
                let diag = &mut adapter.activity_manager.last_transition;
                diag.artwork_request_ms = Some(diag.elapsed_ms(at));
            }
            adapter
                .activity_manager
                .last_transition
                .mark_local_state(mono_now);
        }
        let media = window.global::<yapfast_ui::MediaPlayer>();
        media.set_track_generation(media.get_track_generation().wrapping_add(1));
        adapter.pending_media_seek = None;
        adapter.media_seek_due.stop();
        adapter.media_seek_coalesce.stop();
        adapter.media_seek_deferred = false;
    }
    if let Some(at) = track
        .as_ref()
        .and_then(|track| track.observation.thumbnail_ready)
    {
        adapter
            .activity_manager
            .last_transition
            .mark_thumbnail_ready(at);
    }
    if let Some(track) = track.as_mut() {
        if let Some(seek) = adapter.pending_media_seek.as_mut()
            && let Some(old) = old
            && seek.reconcile(old, track, now, !adapter.media_seek_deferred)
        {
            adapter.pending_media_seek = None;
            adapter.media_seek_due.stop();
        }
        let resumed_with_stale_stamp =
            adapter
                .activity_manager
                .active_media
                .as_ref()
                .is_some_and(|old| {
                    !old.is_playing
                        && track.is_playing
                        && same_track
                        && track.position_updated_ms.is_some()
                        && track.position_updated_ms == old.position_updated_ms
                });
        let changed_with_old_stamp = !same_track
            && old.is_some_and(|old| {
                track.position_updated_ms.is_some()
                    && track.position_updated_ms == old.position_updated_ms
            });
        if resumed_with_stale_stamp || changed_with_old_stamp {
            track.position_updated_ms = Some(now);
        } else {
            track.position_updated_ms.get_or_insert(now);
        }
    }
    adapter.activity_manager.set_media_track(track);
    refresh_game_activity(adapter, window);
    adapter.refresh_own_activity(window);
    tracing::debug!(target: "yapfast_media", source = "smtc", ui_at_ms = now, "activity UI updated");
}

#[cfg(all(windows, not(test)))]
fn apply_media_update_headless(
    adapter: &mut Adapter,
    mut track: Option<yapfast_core::activity::MediaTrack>,
) {
    let now = now_ms();
    if let Some(track) = track.as_mut() {
        track.position_updated_ms.get_or_insert(now);
    }
    adapter.activity_manager.set_media_track(track);
    #[cfg(feature = "discord")]
    {
        publish_music_playback(adapter);
        publish_custom_activity(adapter);
    }
}

pub(super) fn refresh_game_activity(adapter: &mut Adapter, window: &YapfastWindow) {
    refresh_game_activity_inner(adapter, window, true);
}

pub(super) fn refresh_game_activity_ui(adapter: &mut Adapter, window: &YapfastWindow) {
    refresh_game_activity_inner(adapter, window, false);
}

fn refresh_game_activity_inner(
    adapter: &mut Adapter,
    window: &YapfastWindow,
    sync_and_publish: bool,
) {
    // If a Discord user is logged in, sync global sharing state from Discord cloud settings
    if adapter.app.state.discord_user.is_some() {
        adapter
            .activity_manager
            .set_global_sharing(adapter.app.state.discord_show_game);
        window.set_show_game(adapter.app.state.discord_show_game);
    } else {
        window.set_show_game(adapter.activity_manager.global_sharing_enabled);
    }

    // Ensure configured rules exist in registered_apps
    for rule in &adapter.layout.game_activity_rules {
        let key = rule.executable.to_lowercase();
        adapter
            .activity_manager
            .registered_apps
            .entry(key)
            .or_insert_with(|| yapfast_core::activity::AppIdentity {
                id: rule.executable.clone(),
                display_name: rule
                    .custom_name
                    .clone()
                    .unwrap_or_else(|| rule.name.clone()),
                icon_url: Some("icons/play.svg".into()),
                running: false,
                enabled: rule.enabled,
                priority: rule.priority,
                started_ms: None,
                details: None,
                state: None,
                party: None,
                large_image: None,
                large_text: None,
                small_image: None,
                small_text: None,
            });
    }

    if sync_and_publish {
        sync_live_game(adapter);
        #[cfg(feature = "discord")]
        publish_music_playback(adapter);
        #[cfg(feature = "discord")]
        publish_custom_activity(adapter);
    }

    // Populate unified priority rows for Slint
    sync_media_player(adapter, window);
    let app_rows = build_priority_rows(adapter);
    if !window
        .get_detected_apps()
        .iter()
        .eq(app_rows.iter().cloned())
    {
        window.set_detected_apps(ModelRc::new(VecModel::from(app_rows)));
    }
    window.set_active_simulated_scenario(adapter.layout.active_simulated_scenario.unwrap_or(0));

    #[cfg(feature = "discord")]
    {
        let state = &adapter.app.state;
        let simulated = adapter.activity_manager.active_scenario.is_some();
        let (row, status_kind) = if state.discord_linked && !simulated && state.discord_show_game {
            resolve_connected_preview(state, &adapter.activity_manager, now_ms())
        } else {
            let row = local_activity_row(
                &adapter.activity_manager,
                state.discord_playing.as_ref(),
                now_ms(),
            );
            let kind = if row.is_none() {
                yapfast_core::activity::PublicationStatus::None
            } else if simulated {
                yapfast_core::activity::PublicationStatus::Simulated
            } else if state.discord_linked {
                yapfast_core::activity::PublicationStatus::LocalPreviewDisabled
            } else {
                yapfast_core::activity::PublicationStatus::LocalPreview
            };
            (row, kind)
        };
        let status = publication_status_text(status_kind);
        if let Some(row) = row {
            if !window.get_has_game_activity_preview() || window.get_game_activity_preview() != row
            {
                window.set_game_activity_preview(row);
                window.set_has_game_activity_preview(true);
            }
        } else if window.get_has_game_activity_preview() {
            window.set_game_activity_preview(Default::default());
            window.set_has_game_activity_preview(false);
        }
        window.set_game_activity_preview_status(status.into());
        #[cfg(feature = "discord")]
        {
            let rpc_music = state
                .discord_playing
                .as_ref()
                .and_then(|p| p.activity.as_deref())
                .is_some_and(|act| yapfast_discord::activity::music_integration(&act.name));
            let source_kind = adapter.activity_manager.music_source_kind(rpc_music);
            window.set_music_source_badge(music_source_text(source_kind).into());
            window.set_music_missing_hint(music_missing_details_hint(adapter).into());
            let media = window.global::<yapfast_ui::MediaPlayer>();
            let manager = &mut adapter.activity_manager;
            let observed_rpc = state
                .discord_playing
                .as_ref()
                .and_then(|playing| Some((playing.activity.as_deref()?, playing.rpc_timing?)))
                .filter(|_| state.discord_show_game && !simulated);
            if let Some(track) = manager.active_media.as_ref() {
                let diag = &mut manager.last_transition;
                if let Some(start) = diag.started_at
                    && diag.local_state_ms.is_some()
                {
                    let now = std::time::Instant::now();
                    if media.get_has_track()
                        && media.get_title().as_str() == track.title
                        && media.get_artist().as_str() == track.artist
                    {
                        diag.mark_ui_title(now);
                        if track.thumbnail.is_some() && media.get_cover().size().width > 0 {
                            diag.mark_ui_artwork(now);
                        }
                    }
                    if let Some((raw, timing)) = observed_rpc
                        && timing.received >= start
                        && track.source.as_deref().is_none_or(|source| {
                            source.eq_ignore_ascii_case(&raw.name)
                                || source == "WebView2"
                                || yapfast_discord::activity::browser_media_source(source)
                        })
                        && (track.album.is_empty()
                            || raw
                                .large_text
                                .as_deref()
                                .is_none_or(|album| album.is_empty() || track.album == album))
                        && music_playback(track, now_ms()).matches(raw)
                    {
                        diag.observe_rpc(timing);
                    }
                    let proof = &state.discord_presence_preview.timing;
                    if let Some(queued) = proof.queued.filter(|at| *at >= start)
                        && proof
                            .activity
                            .as_deref()
                            .is_some_and(|act| music_playback(track, now_ms()).matches(act))
                    {
                        diag.queued_ms
                            .get_or_insert(queued.duration_since(start).as_millis() as u64);
                        if let Some(at) = proof.eligible {
                            diag.eligible_ms.get_or_insert(
                                at.saturating_duration_since(start).as_millis() as u64,
                            );
                        }
                        if let Some(at) = proof.written {
                            diag.mark_op3_written(at);
                        }
                        if let Some(at) = proof.confirmed {
                            diag.mark_confirmed(at);
                        }
                    }
                }
            } else if let Some((_, timing)) = observed_rpc {
                // RPC without SMTC can only be timed from IPC receipt, not from
                // a guessed player action. Duplicate artwork updates keep that origin.
                let diag = &mut manager.last_transition;
                if diag.started_at.is_none_or(|at| timing.received > at)
                    && diag.rpc_received != Some(timing.received)
                {
                    diag.begin(timing.received, false);
                }
                diag.observe_rpc(timing);
            }
            if window.get_music_diag_open()
                && window.get_settings_section() == 8
                && window.get_settings_open()
            {
                window.set_music_transition_diag(
                    format_transition_diagnostics(&manager.last_transition).into(),
                );
            }
        }
    }
}

fn visible_priority_ids_with_media(adapter: &Adapter, media_id: Option<&str>) -> Vec<String> {
    adapter
        .activity_manager
        .ordered_priority_ids(adapter.layout.custom_activity_plugin)
        .into_iter()
        .filter(|id| {
            if id == yapfast_core::activity::CUSTOM_ACTIVITY_ID {
                return true;
            }
            if let Some(app) = adapter.activity_manager.registered_apps.get(id) {
                return adapter
                    .activity_manager
                    .rule_for(&app.id)
                    .is_none_or(|rule| {
                        app.running || app.id.eq_ignore_ascii_case(&rule.executable)
                    });
            }
            media_id == Some(id.as_str())
        })
        .collect()
}

fn visible_priority_ids(adapter: &Adapter) -> Vec<String> {
    let media_id = adapter
        .activity_manager
        .raw_media()
        .filter(|track| !track.requires_music_rpc)
        .and_then(|_| adapter.activity_manager.media_priority_id());
    visible_priority_ids_with_media(adapter, media_id.as_deref())
}

fn normalize_activity_token(text: &str) -> String {
    let trimmed = text.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let stem = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    stem.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn redundant_subtitle(name: &str, subtitle: &str) -> bool {
    let sub = subtitle.trim();
    if sub.is_empty() {
        return true;
    }
    let norm_name = normalize_activity_token(name);
    let norm_sub = normalize_activity_token(sub);
    !norm_name.is_empty() && norm_name == norm_sub
}

fn remote_icon_url(candidate: Option<&str>) -> SharedString {
    candidate
        .map(str::trim)
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(SharedString::from)
        .unwrap_or_default()
}

#[cfg(windows)]
fn extract_exe_icon_rgba(id: &str, name: &str) -> Option<(u32, u32, Vec<u8>)> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
        GetDIBits, GetObjectW, ReleaseDC,
    };
    use windows_sys::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: paired with a successful `CoInitializeEx` on this worker thread.
                unsafe { CoUninitialize() };
            }
        }
    }
    // SAFETY: initializes COM STA for `SHGetFileInfoW` on this blocking worker thread.
    let com_ok =
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok() };
    let _com = ComGuard(com_ok);

    #[cfg(feature = "discord")]
    let path: Option<PathBuf> = yapfast_discord::game_detection::executable_path(id)
        .or_else(|| yapfast_discord::game_detection::executable_path(name));
    #[cfg(not(feature = "discord"))]
    let path: Option<PathBuf> = {
        let _ = name;
        let p = std::path::Path::new(id);
        p.is_file().then(|| p.to_path_buf())
    };

    path.and_then(|exe_path| {
        struct IconGuard(windows_sys::Win32::UI::WindowsAndMessaging::HICON);
        impl Drop for IconGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` is an HICON owned by this guard.
                    unsafe { DestroyIcon(self.0) };
                }
            }
        }
        struct ObjGuard(windows_sys::Win32::Graphics::Gdi::HGDIOBJ);
        impl Drop for ObjGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` is an HBITMAP owned by this guard.
                    unsafe { DeleteObject(self.0) };
                }
            }
        }
        struct DcGuard(windows_sys::Win32::Graphics::Gdi::HDC);
        impl Drop for DcGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: `self.0` was obtained from `GetDC(NULL)`.
                    unsafe { ReleaseDC(std::ptr::null_mut(), self.0) };
                }
            }
        }

        let wide: Vec<u16> = exe_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut sfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
        let res = unsafe {
            SHGetFileInfoW(
                wide.as_ptr(),
                0,
                &mut sfi,
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON,
            )
        };
        if res == 0 || sfi.hIcon.is_null() {
            return None;
        }
        let icon = IconGuard(sfi.hIcon);
        let mut info: ICONINFO = unsafe { std::mem::zeroed() };
        if unsafe { GetIconInfo(icon.0, &mut info) } == 0 {
            return None;
        }
        let color_bmp = ObjGuard(info.hbmColor as _);
        let _mask_bmp = ObjGuard(info.hbmMask as _);
        if color_bmp.0.is_null() {
            return None;
        }
        let mut bmp: BITMAP = unsafe { std::mem::zeroed() };
        if unsafe {
            GetObjectW(
                color_bmp.0,
                std::mem::size_of::<BITMAP>() as i32,
                &mut bmp as *mut _ as _,
            )
        } == 0
            || bmp.bmWidth <= 0
            || bmp.bmHeight <= 0
            || bmp.bmWidth > 256
            || bmp.bmHeight > 256
        {
            return None;
        }
        let (w, h) = (bmp.bmWidth as u32, bmp.bmHeight as u32);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..unsafe { std::mem::zeroed() }
            },
            bmiColors: [unsafe { std::mem::zeroed() }; 1],
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let hdc = DcGuard(unsafe { GetDC(std::ptr::null_mut()) });
        if hdc.0.is_null() {
            return None;
        }
        let lines = unsafe {
            GetDIBits(
                hdc.0,
                color_bmp.0 as _,
                0,
                h,
                pixels.as_mut_ptr() as _,
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            return None;
        }
        let has_alpha = pixels.chunks_exact(4).any(|px| px[3] != 0);
        for px in pixels.chunks_exact_mut(4) {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = if has_alpha {
                a
            } else if r | g | b != 0 {
                255
            } else {
                0
            };
        }
        Some((w, h, pixels))
    })
}

#[cfg(windows)]
fn extract_exe_icon(adapter: &Adapter, id: &str, name: &str) -> Option<slint::Image> {
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Clone)]
    enum Entry {
        Pending,
        Ready(Option<slint::Image>),
    }

    thread_local! {
        static CACHE: RefCell<HashMap<String, Entry>> = RefCell::new(HashMap::new());
    }

    let key = id.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }
    let hit = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        match cache.get(&key) {
            Some(Entry::Ready(img)) => return Some(img.clone()),
            Some(Entry::Pending) => return Some(None),
            None => {}
        }
        if cfg!(test) {
            return Some(None);
        }
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(key.clone(), Entry::Pending);
        None
    });
    if let Some(resolved) = hit {
        return resolved;
    }

    let id_owned = id.to_owned();
    let name_owned = name.to_owned();
    let window_weak = adapter.window.clone();
    adapter.runtime.handle().spawn_blocking(move || {
        let extracted = extract_exe_icon_rgba(&id_owned, &name_owned);
        let _ = slint::invoke_from_event_loop(move || {
            let image = extracted.map(|(w, h, pixels)| {
                let buffer =
                    slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&pixels, w, h);
                slint::Image::from_rgba8(buffer)
            });
            CACHE.with(|cache| {
                cache.borrow_mut().insert(key, Entry::Ready(image.clone()));
            });
            if let (Some(img), Some(window)) = (image, window_weak.upgrade()) {
                let model = window.get_detected_apps();
                for row_idx in 0..model.row_count() {
                    if let Some(mut row) = model.row_data(row_idx)
                        && row.id.as_str() == id_owned
                        && row.icon_url.is_empty()
                    {
                        row.icon_image = img;
                        model.set_row_data(row_idx, row);
                        break;
                    }
                }
            }
        });
    });
    None
}

#[cfg(not(windows))]
fn extract_exe_icon(_adapter: &Adapter, _id: &str, _name: &str) -> Option<slint::Image> {
    None
}

fn build_priority_rows(adapter: &Adapter) -> Vec<DetectedAppRow> {
    use yapfast_core::activity::CustomActivityKind;
    let media_id = adapter
        .activity_manager
        .raw_media()
        .filter(|track| !track.requires_music_rpc)
        .and_then(|_| adapter.activity_manager.media_priority_id());
    let visible = visible_priority_ids_with_media(adapter, media_id.as_deref());
    let mut rows = Vec::with_capacity(visible.len());
    for id in visible {
        if id == yapfast_core::activity::CUSTOM_ACTIVITY_ID {
            let custom = &adapter.layout.custom_activity;
            let verb = match custom.kind {
                CustomActivityKind::Playing => super::i18n::tr("Playing", "Играет"),
                CustomActivityKind::Listening => super::i18n::tr("Listening", "Слушает"),
                CustomActivityKind::Watching => super::i18n::tr("Watching", "Смотрит"),
                CustomActivityKind::Competing => super::i18n::tr("Competing", "Соревнуется"),
                CustomActivityKind::Streaming => super::i18n::tr("Streaming", "Стримит"),
            };
            let fallback_kind = match custom.kind {
                CustomActivityKind::Listening => 1,
                CustomActivityKind::Watching | CustomActivityKind::Streaming => 2,
                CustomActivityKind::Competing => 3,
                CustomActivityKind::Playing => 4,
            };
            let icon_url = remote_icon_url(Some(&custom.large_image));
            rows.push(DetectedAppRow {
                id: id.into(),
                name: if custom.name.trim().is_empty() {
                    super::i18n::tr("Custom Activity", "Пользовательская активность").into()
                } else {
                    custom.name.trim().into()
                },
                subtitle: format!(
                    "{verb} · {}",
                    super::i18n::tr("Custom Rich Presence", "Свой Rich Presence")
                )
                .into(),
                kind: "CUSTOM".into(),
                icon_url,
                icon_image: Default::default(),
                fallback_kind,
                running: custom.is_active(),
                enabled: custom.enabled,
                removable: false,
            });
            continue;
        }
        if let Some(app) = adapter.activity_manager.registered_apps.get(&id) {
            let is_media = media_id.as_deref() == Some(id.as_str());
            let subtitle_raw =
                if !is_media && app.details.as_deref().is_some_and(|d| !d.trim().is_empty()) {
                    app.details.as_deref().unwrap_or_default()
                } else {
                    app.id.as_str()
                };
            let subtitle = if redundant_subtitle(&app.display_name, subtitle_raw) {
                SharedString::default()
            } else {
                subtitle_raw.into()
            };
            let icon_url = {
                let large = remote_icon_url(app.large_image.as_deref());
                if !large.is_empty() {
                    large
                } else {
                    remote_icon_url(app.icon_url.as_deref())
                }
            };
            let icon_image = if icon_url.is_empty() && !is_media {
                extract_exe_icon(adapter, &app.id, &app.display_name).unwrap_or_default()
            } else {
                Default::default()
            };
            rows.push(DetectedAppRow {
                id: app.id.as_str().into(),
                name: app.display_name.as_str().into(),
                subtitle,
                kind: if is_media { "MEDIA" } else { "" }.into(),
                icon_url,
                icon_image,
                fallback_kind: if is_media { 1 } else { 0 },
                running: app.running,
                enabled: adapter
                    .activity_manager
                    .rule_for(&app.id)
                    .map_or(app.enabled, |rule| rule.enabled),
                removable: true,
            });
            continue;
        }
        if let Some(track) = adapter
            .activity_manager
            .raw_media()
            .filter(|_| media_id.as_deref() == Some(id.as_str()))
        {
            let title = track
                .source
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&track.title);
            let raw_sub = if track.artist.trim().is_empty() {
                track.title.clone()
            } else {
                format!("{} - {}", track.title, track.artist)
            };
            let subtitle = if redundant_subtitle(title, &raw_sub) {
                SharedString::default()
            } else {
                raw_sub.into()
            };
            let icon_url = remote_icon_url(track.thumbnail_url.as_deref());
            let icon_image = track
                .thumbnail
                .as_deref()
                .map(super::pictures::picture)
                .unwrap_or_default();
            rows.push(DetectedAppRow {
                id: id.as_str().into(),
                name: title.into(),
                subtitle,
                kind: "MEDIA".into(),
                icon_url,
                icon_image,
                fallback_kind: 1,
                running: track.is_playing,
                enabled: adapter.activity_manager.activity_enabled(&id),
                removable: false,
            });
        }
    }
    rows
}

pub(super) fn sync_live_game(adapter: &mut Adapter) {
    // Sync live playing application (e.g. from Discord RPC or local game detection)
    let is_custom_echo = |playing: &yapfast_core::chat::Playing| {
        #[cfg(feature = "discord")]
        {
            adapter
                .published_custom_activity
                .as_ref()
                .is_some_and(|custom| custom.name.trim().eq_ignore_ascii_case(playing.name.trim()))
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = playing;
            false
        }
    };
    let eligible_activity = |activity: &yapfast_core::chat::Activity| -> bool {
        #[cfg(feature = "discord")]
        {
            activity.eligible_for_own_presence()
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = activity;
            false
        }
    };
    if let Some(playing) = adapter
        .app
        .state
        .discord_playing
        .as_ref()
        .filter(|playing| {
            !is_custom_echo(playing) && playing.activity.as_deref().is_none_or(eligible_activity)
        })
    {
        let rule = adapter.activity_manager.rule_for(&playing.name);
        let key = rule.map_or_else(
            || playing.name.to_lowercase(),
            |rule| rule.executable.to_lowercase(),
        );
        let rule_enabled = rule.is_none_or(|rule| rule.enabled);
        let rule_priority = rule.map_or(0, |rule| rule.priority);
        let display_name = rule
            .and_then(|rule| rule.custom_name.as_ref())
            .unwrap_or(&playing.name)
            .clone();

        if let Some(old_key) = &adapter.activity_manager.live_rpc_app_id
            && old_key != &key
            && let Some(old_app) = adapter.activity_manager.registered_apps.get_mut(old_key)
        {
            old_app.running = false;
        }
        adapter.activity_manager.live_rpc_app_id = Some(key.clone());

        #[cfg(feature = "discord")]
        let (rpc_large, rpc_details, rpc_state) = {
            let rpc_ref = playing.activity.as_deref();
            (
                rpc_ref
                    .and_then(|activity| activity.large_image.as_deref())
                    .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
                    .map(str::to_owned),
                rpc_ref
                    .and_then(|activity| activity.details.as_deref())
                    .map(str::to_owned),
                rpc_ref
                    .and_then(|activity| activity.state.as_deref())
                    .map(str::to_owned),
            )
        };
        #[cfg(not(feature = "discord"))]
        let (rpc_large, rpc_details, rpc_state): (
            Option<String>,
            Option<String>,
            Option<String>,
        ) = (None, None, None);

        adapter
            .activity_manager
            .registered_apps
            .entry(key.clone())
            .and_modify(|app| {
                app.running = true;
                app.enabled = rule_enabled;
                app.priority = rule_priority;
                app.display_name.clone_from(&display_name);
                app.started_ms = playing.started_ms.or(app.started_ms);
                if rpc_large.is_some() {
                    app.large_image.clone_from(&rpc_large);
                    app.icon_url.clone_from(&rpc_large);
                }
                if rpc_details.is_some() {
                    app.details.clone_from(&rpc_details);
                }
                if rpc_state.is_some() {
                    app.state.clone_from(&rpc_state);
                }
            })
            .or_insert_with(|| yapfast_core::activity::AppIdentity {
                id: key,
                display_name,
                icon_url: rpc_large.clone(),
                running: true,
                enabled: rule_enabled,
                priority: rule_priority,
                started_ms: playing.started_ms,
                details: rpc_details,
                state: rpc_state,
                party: None,
                large_image: rpc_large,
                large_text: None,
                small_image: None,
                small_text: None,
            });
    } else if let Some(old_key) = adapter.activity_manager.live_rpc_app_id.take()
        && let Some(old_app) = adapter.activity_manager.registered_apps.get_mut(&old_key)
    {
        old_app.running = false;
    }
}

#[cfg(feature = "discord")]
fn music_playback(
    track: &yapfast_core::activity::MediaTrack,
    now: u64,
) -> yapfast_discord::own_activity::MusicPlayback {
    yapfast_discord::own_activity::MusicPlayback {
        soundcloud_source: track
            .source
            .as_deref()
            .is_some_and(|source| source.eq_ignore_ascii_case("SoundCloud")),
        title: track.title.clone(),
        artist: track.artist.clone(),
        duration_ms: track.duration_ms,
        position_ms: if track.is_playing {
            0
        } else {
            track.position_ms
        },
        start_ms: track.is_playing.then(|| {
            track
                .position_updated_ms
                .unwrap_or(now)
                .saturating_sub(track.position_ms)
        }),
    }
}

#[cfg(feature = "discord")]
pub(super) fn publish_custom_activity(adapter: &mut Adapter) {
    let opt = |value: &str| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let desired = (adapter.layout.custom_activity_plugin
        && adapter.activity_manager.global_sharing_enabled)
        .then_some(adapter.activity_manager.custom_activity.as_ref())
        .flatten()
        .filter(|custom| custom.is_active())
        .map(|custom| yapfast_discord::own_activity::CustomPresence {
            kind: custom.kind.discord_type(),
            name: custom.name.trim().to_owned(),
            details: opt(&custom.details),
            state: opt(&custom.state),
            large_image: opt(&custom.large_image),
            large_text: opt(&custom.large_text),
            small_image: opt(&custom.small_image),
            small_text: opt(&custom.small_text),
            stream_url: custom.valid_stream_url().map(str::to_owned),
            start_ms: custom
                .show_elapsed
                .then(|| custom.started_ms.unwrap_or_else(now_ms)),
            supersedes_detected: adapter.activity_manager.custom_outranks_detected(),
        });
    if desired != adapter.published_custom_activity
        && adapter.app.state.discord_online
        && let Some(backend) = &adapter.backend
        && backend
            .send(Command::Discord(
                yapfast_core::chat::DiscordCommand::CustomActivity(desired.clone().map(Box::new)),
            ))
            .is_ok()
    {
        adapter.published_custom_activity = desired;
    }
}

#[cfg(feature = "discord")]
pub(super) fn publish_music_playback(adapter: &mut Adapter) {
    if adapter.app.state.discord_online
        && let Some(backend) = &adapter.backend
    {
        let playback = adapter
            .activity_manager
            .active_media
            .as_ref()
            .filter(|track| {
                (adapter.activity_manager.keep_music_while_paused || track.is_playing)
                    && track
                        .source
                        .as_deref()
                        .is_none_or(|source| adapter.activity_manager.activity_enabled(source))
            })
            .map(|track| music_playback(track, now_ms()));
        let changed = match (&playback, &adapter.published_music) {
            (Some(next), Some(previous)) => !next.same_published_timeline(previous),
            _ => playback != adapter.published_music,
        };
        if changed
            && backend
                .send(Command::Discord(
                    yapfast_core::chat::DiscordCommand::MusicPlayback(playback.clone()),
                ))
                .is_ok()
        {
            tracing::debug!(target: "yapfast_media",
                soundcloud = playback.as_ref().is_some_and(|track| track.soundcloud_source),
                corr_id = playback.as_ref().map(|track| yapfast_discord::own_activity::trace_track(&track.title)),
                duration_ms = playback.as_ref().map(|track| track.duration_ms),
                paused = playback.as_ref().is_some_and(|track| track.start_ms.is_none()),
                "smtc_received");
            adapter.published_music = playback;
        }
    }
}

#[cfg(feature = "discord")]
pub(super) fn publication_status_text(
    status: yapfast_core::activity::PublicationStatus,
) -> &'static str {
    use yapfast_core::activity::PublicationStatus;
    match status {
        PublicationStatus::None => "",
        PublicationStatus::NowPlaying => super::i18n::tr("Now playing", "Сейчас играет"),
        PublicationStatus::UpdatingOnDiscord => {
            super::i18n::tr("Updating on Discord…", "Обновляется в Discord…")
        }
        PublicationStatus::SentToDiscord => {
            super::i18n::tr("Sent to Discord", "Отправлено в Discord")
        }
        PublicationStatus::ActiveOnDiscord => {
            super::i18n::tr("Active on Discord", "Активно в Discord")
        }
        PublicationStatus::RateLimited => {
            super::i18n::tr("Waiting for Discord rate limit", "Ожидание лимита Discord")
        }
        PublicationStatus::Unavailable => super::i18n::tr(
            "Discord publication unavailable",
            "Публикация в Discord недоступна",
        ),
        PublicationStatus::LocalPreviewDisabled => super::i18n::tr(
            "Local preview (sharing disabled)",
            "Локальный предпросмотр (показ отключён)",
        ),
        PublicationStatus::LocalPreview => {
            super::i18n::tr("Local preview", "Локальный предпросмотр")
        }
        PublicationStatus::Simulated => {
            super::i18n::tr("SIMULATED SCENARIO (TEST/DEMO)", "СИМУЛЯЦИЯ (ТЕСТ/ДЕМО)")
        }
    }
}

#[cfg(feature = "discord")]
#[allow(dead_code)]
pub(super) fn music_source_text(kind: yapfast_core::activity::MusicSourceKind) -> &'static str {
    use yapfast_core::activity::MusicSourceKind;
    match kind {
        MusicSourceKind::None => super::i18n::tr("None", "Нет"),
        MusicSourceKind::Smtc => "SMTC",
        MusicSourceKind::Rpc => "RPC",
        MusicSourceKind::SmtcAndRpc => "SMTC + RPC",
    }
}

#[cfg(feature = "discord")]
#[allow(dead_code)]
pub(super) fn music_missing_details_hint(adapter: &Adapter) -> String {
    let rpc_music = adapter
        .app
        .state
        .discord_playing
        .as_ref()
        .and_then(|p| p.activity.as_deref())
        .is_some_and(|act| yapfast_discord::activity::music_integration(&act.name));
    let Some(track) = adapter.activity_manager.raw_media() else {
        if rpc_music {
            return String::new();
        }
        return super::i18n::tr(
            "No active desktop media session detected.",
            "Активная медиа-сессия не обнаружена.",
        )
        .to_owned();
    };
    let mut notes: Vec<&'static str> = Vec::new();
    let preview = &adapter.app.state.discord_presence_preview;
    let sent_has_art = preview
        .sent
        .as_deref()
        .and_then(|a| a.large_image.as_deref())
        .is_some_and(|u| !u.is_empty());
    if track.thumbnail.is_none() && !sent_has_art {
        notes.push(super::i18n::tr(
            "Artwork unavailable: player did not supply a local thumbnail or Discord proxy has not resolved it yet.",
            "Обложка недоступна: плеер не передал миниатюру или прокси Discord ещё не обработал её.",
        ));
    }
    if !rpc_music {
        notes.push(super::i18n::tr(
            "Activity buttons require a local RPC integration (SMTC supplies metadata and timeline only).",
            "Кнопки активности требуют локальной RPC-интеграции (SMTC передаёт только метаданные и время).",
        ));
    }
    notes.join(" ")
}

#[cfg(feature = "discord")]
pub(super) fn format_transition_diagnostics(
    diag: &yapfast_core::activity::TrackTransitionDiag,
) -> String {
    if diag.started_at.is_none() {
        return super::i18n::tr(
            "No track transition recorded yet.",
            "Переходы треков ещё не зафиксированы.",
        )
        .to_owned();
    }
    let unit = super::i18n::tr("ms", "мс");
    let fmt = |v: Option<u64>| v.map_or_else(|| "—".to_owned(), |ms| format!("{ms} {unit}"));
    if super::i18n::is_ru() {
        format!(
            "Переход #{}: SMTC={} · Локально={} · UI заголовок={} · Запрос обложки={} · Миниатюра={} · UI обложка={} · RPC={} · Внешняя обложка={} → {} · Очередь={} · Слот={} · OP3={} · Подтв.={}",
            diag.generation,
            fmt(diag.smtc_metadata_ms),
            fmt(diag.local_state_ms),
            fmt(diag.ui_title_ms),
            fmt(diag.artwork_request_ms),
            fmt(diag.thumbnail_ready_ms),
            fmt(diag.ui_artwork_ms),
            fmt(diag.rpc_metadata_ms),
            fmt(diag.external_started_ms),
            fmt(diag.external_finished_ms),
            fmt(diag.queued_ms),
            fmt(diag.eligible_ms),
            fmt(diag.op3_written_ms),
            fmt(diag.confirmed_ms),
        )
    } else {
        format!(
            "Transition #{}: SMTC={} · Local={} · UI title={} · Art request={} · Thumb={} · UI art={} · RPC={} · External art={} → {} · Queue={} · Eligible={} · OP3={} · Confirmed={}",
            diag.generation,
            fmt(diag.smtc_metadata_ms),
            fmt(diag.local_state_ms),
            fmt(diag.ui_title_ms),
            fmt(diag.artwork_request_ms),
            fmt(diag.thumbnail_ready_ms),
            fmt(diag.ui_artwork_ms),
            fmt(diag.rpc_metadata_ms),
            fmt(diag.external_started_ms),
            fmt(diag.external_finished_ms),
            fmt(diag.queued_ms),
            fmt(diag.eligible_ms),
            fmt(diag.op3_written_ms),
            fmt(diag.confirmed_ms),
        )
    }
}

#[cfg(feature = "discord")]
fn same_preview_activity(
    manager: &yapfast_core::activity::ActivityManager,
    local: &ActivityRow,
    sent: &yapfast_core::chat::Activity,
    now: u64,
) -> bool {
    if let Some(track) = manager.enabled_media()
        && (local.name.as_str() == track.title
            || local.name.as_str() == sent.details.as_deref().unwrap_or_default())
    {
        if let Some(source) = track.source.as_deref()
            && source != "WebView2"
            && !sent.name.eq_ignore_ascii_case(source)
        {
            return false;
        }
        if !track.album.is_empty()
            && sent
                .large_text
                .as_deref()
                .is_some_and(|album| !album.is_empty() && album != track.album)
        {
            return false;
        }
        return music_playback(track, now).matches(sent);
    }
    let row = profile::activity_row(sent);
    local.name == row.name
        && local.details == row.details
        && local.state == row.state
        && local.paused == row.paused
}

#[cfg(feature = "discord")]
fn resolve_connected_preview(
    state: &yapfast_core::application::AppState,
    manager: &yapfast_core::activity::ActivityManager,
    now: u64,
) -> (
    Option<ActivityRow>,
    yapfast_core::activity::PublicationStatus,
) {
    use yapfast_core::activity::PublicationStatus;

    let local_row = local_activity_row(manager, state.discord_playing.as_ref(), now);
    if !state.discord_online {
        return match local_row {
            Some(row) => (Some(row), PublicationStatus::Unavailable),
            None => (None, PublicationStatus::None),
        };
    }

    let preview = &state.discord_presence_preview;
    let sent_row = preview.sent.as_deref().map(profile::activity_row);
    let sent_status = || {
        if preview.rate_limited {
            PublicationStatus::RateLimited
        } else if preview.pending {
            PublicationStatus::UpdatingOnDiscord
        } else if preview.server_confirmed && preview.confirmed_matches_latest {
            PublicationStatus::ActiveOnDiscord
        } else {
            PublicationStatus::SentToDiscord
        }
    };

    match (local_row, sent_row) {
        (Some(local), Some(mut sent))
            if local.paused == sent.paused
                && preview
                    .sent
                    .as_deref()
                    .is_some_and(|rpc| same_preview_activity(manager, &local, rpc, now)) =>
        {
            // Apply locally available SMTC artwork immediately when Discord has not supplied a cover URL.
            if sent.large_url.is_empty() && local.artwork.size().width > 0 {
                sent.artwork = local.artwork;
            }
            (Some(sent), sent_status())
        }
        (Some(local), Some(_stale_sent)) => {
            let status = if preview.rate_limited {
                PublicationStatus::RateLimited
            } else if preview.pending {
                PublicationStatus::UpdatingOnDiscord
            } else {
                PublicationStatus::NowPlaying
            };
            (Some(local), status)
        }
        (Some(local), None) => {
            let status = if preview.rate_limited {
                PublicationStatus::RateLimited
            } else if preview.pending {
                PublicationStatus::UpdatingOnDiscord
            } else {
                PublicationStatus::NowPlaying
            };
            (Some(local), status)
        }
        (None, Some(_))
            if preview.sent.as_ref().is_some_and(|act| {
                !manager.activity_enabled(&act.name)
                    || (!manager.keep_music_while_paused
                        && manager
                            .active_media
                            .as_ref()
                            .is_some_and(|track| !track.is_playing)
                        && yapfast_discord::activity::music_integration(&act.name))
            }) =>
        {
            (None, PublicationStatus::None)
        }
        (None, Some(sent)) => (Some(sent), sent_status()),
        (None, None) => (None, PublicationStatus::None),
    }
}

#[cfg(feature = "discord")]
pub(super) fn own_activity_rows(
    state: &yapfast_core::application::AppState,
    manager: &yapfast_core::activity::ActivityManager,
    fallback: &yapfast_core::chat::Activities,
) -> ModelRc<ActivityRow> {
    use yapfast_core::activity::activity_key;

    if !manager.global_sharing_enabled {
        return ModelRc::default();
    }
    if state.discord_linked && manager.active_scenario.is_none() {
        if !state.discord_online || !state.discord_show_game {
            return ModelRc::default();
        }
        let (row, _) = resolve_connected_preview(state, manager, now_ms());
        let rows: Vec<ActivityRow> = row.into_iter().collect();
        return ModelRc::new(VecModel::from(rows));
    }
    let playing = state.discord_playing.as_ref();
    let now = now_ms();
    let mut rows: Vec<_> = local_activity_row(manager, playing, now)
        .into_iter()
        .collect();
    let live = playing.map(|playing| activity_key(&playing.name));
    rows.extend(
        fallback
            .iter()
            .filter(|activity| {
                manager.activity_enabled(&activity.name)
                    && activity.eligible_for_own_presence()
                    && live
                        .as_ref()
                        .is_none_or(|live| activity_key(&activity.name) != *live)
            })
            .filter_map(|activity| {
                if let Some(track) = matching_track(manager, activity, now) {
                    Some(media_row(track, Some(activity), now))
                } else if activity.application_id.is_some()
                    && yapfast_discord::activity::music_integration(&activity.name)
                {
                    // An old profile snapshot cannot keep a local music RPC alive.
                    None
                } else {
                    Some(profile::activity_row(activity))
                }
            }),
    );
    ModelRc::new(VecModel::from(rows))
}

#[cfg(feature = "discord")]
pub(super) fn local_activity_row(
    manager: &yapfast_core::activity::ActivityManager,
    playing: Option<&yapfast_core::chat::Playing>,
    now: u64,
) -> Option<crate::ui::ActivityRow> {
    use yapfast_core::activity::SelectedActivity;

    let selected = manager.resolve(now);
    if let SelectedActivity::Game(app) = &selected
        && manager.active_scenario.is_none()
        && manager
            .live_rpc_app_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(&app.id))
        && let Some(rpc) = playing
            .and_then(|playing| playing.activity.as_deref())
            .filter(|activity| activity.eligible_for_own_presence())
    {
        let mut row = if let Some(track) = matching_track(manager, rpc, now) {
            media_row(track, Some(rpc), now)
        } else if rpc.name.eq_ignore_ascii_case("SoundCloud")
            && let Some(track) = manager.enabled_media().filter(|track| {
                track
                    .source
                    .as_deref()
                    .is_some_and(|source| source.eq_ignore_ascii_case("SoundCloud"))
                    && !track.title.trim().is_empty()
            })
        {
            media_row(track, None, now)
        } else {
            profile::activity_row(rpc)
        };
        if playing.is_some_and(|playing| app.display_name != playing.name)
            && !rpc.name.eq_ignore_ascii_case("SoundCloud")
        {
            row.name = app.display_name.as_str().into();
        }
        return Some(row);
    }
    if let SelectedActivity::Media(track) = &selected {
        return Some(media_row(track, None, now));
    }
    let activity = selected.into_discord_activity(now)?;
    let mut row = profile::activity_row(&activity);
    clear_builtin_art(&mut row);
    Some(row)
}

#[cfg(feature = "discord")]
fn matching_track<'a>(
    manager: &'a yapfast_core::activity::ActivityManager,
    rpc: &yapfast_core::chat::Activity,
    now: u64,
) -> Option<&'a yapfast_core::activity::MediaTrack> {
    let track = manager
        .enabled_media()
        .filter(|track| music_playback(track, now).matches(rpc));
    tracing::debug!(target: "yapfast_media", source = "rpc", smtc_available = manager.enabled_media().is_some(), matched = track.is_some(), paused = ?track.map(|track| !track.is_playing), position_ms = ?track.map(|track| track.position_ms), "media activity selection");
    track
}

#[cfg(feature = "discord")]
fn media_row(
    track: &yapfast_core::activity::MediaTrack,
    rpc: Option<&yapfast_core::chat::Activity>,
    now: u64,
) -> ActivityRow {
    use yapfast_core::activity::SelectedActivity;
    let media = SelectedActivity::Media(track.clone())
        .into_discord_activity(now)
        .unwrap();
    let mut row = if let Some(rpc) = rpc {
        let mut rpc = rpc.clone();
        rpc.kind = yapfast_core::chat::ActivityKind::Listening;
        rpc.start = media.start;
        rpc.end = media.end;
        if track.thumbnail_url.is_some() {
            rpc.large_image = media.large_image;
        }
        profile::activity_row(&rpc)
    } else {
        profile::activity_row(&media)
    };
    clear_builtin_art(&mut row);
    if rpc.is_none()
        && let Some(source) = track
            .source
            .as_deref()
            .map(str::trim)
            .filter(|source| !source.is_empty())
    {
        let prefix = super::i18n::tr("Listening to", "Слушает");
        row.heading = format!("{prefix} {source}").into();
    }
    if let Some(art) = track.thumbnail.as_deref() {
        row.artwork = super::pictures::picture(art);
    }
    if !track.is_playing {
        row.paused = true;
        row.paused_position = (track.position_ms / 1000).min(i32::MAX as u64) as i32;
        row.details = profile::format_paused_label(track.position_ms, track.duration_ms).into();
        row.state = SharedString::default();
        row.start = 0;
        row.end = 0;
    }
    tracing::debug!(target: "yapfast_media", source = "smtc", paused = row.paused, position_ms = track.position_ms, "media card position");
    row
}

#[cfg(feature = "discord")]
fn clear_builtin_art(row: &mut ActivityRow) {
    if row.large_url.starts_with("icons/") {
        row.large_url = Default::default();
    }
    if row.small_url.starts_with("icons/") {
        row.small_url = Default::default();
    }
}

#[cfg(all(test, feature = "discord"))]
#[cfg(feature = "discord")]
#[test]
fn dock_accepts_only_music_sessions_with_matching_identity() {
    use yapfast_core::activity::windows_smtc::{MediaSessionState, PlaybackType};
    let mut smtc = MediaSessionState::new();
    smtc.on_session_changed("msedgewebview2.exe".into());
    smtc.on_media_properties_changed("Song".into(), "Artist".into(), String::new());
    smtc.playback_type = PlaybackType::Music;
    let track = smtc.to_media_track().unwrap();
    let activity = |name: &str, title: &str| {
        yapfast_discord::activity::activities(&serde_json::json!([{
            "type": 2, "name": name, "details": title, "state": "Artist"
        }]))[0]
            .clone()
    };
    assert_eq!(player_source(&track, None), None);
    assert_eq!(
        player_source(&track, Some(&activity("YouTube", "Song"))),
        None
    );
    assert_eq!(
        player_source(&track, Some(&activity("SoundCloud", "Previous"))),
        None
    );
    assert_eq!(
        player_source(&track, Some(&activity("SoundCloud", "Song"))),
        Some("SoundCloud")
    );

    smtc.on_session_changed("soundcloud-rs.exe".into());
    smtc.on_media_properties_changed("Song".into(), "Artist".into(), String::new());
    let paused = smtc.to_media_track().unwrap();
    assert!(!paused.is_playing);
    assert_eq!(player_source(&paused, None), Some("SoundCloud"));

    // New native Rust SoundCloud client (`soundcloud-native.exe` / `soundcloud-native-ui.exe`)
    // must appear in the theme media player both while playing and while paused without RPC.
    for app_id in [
        "soundcloud-native.exe",
        r"C:\soundcloud-native\target\release\soundcloud-native.exe",
        "soundcloud-native-ui.exe",
    ] {
        let mut native = MediaSessionState::new();
        native.on_session_changed(app_id.into());
        native.on_media_properties_changed(
            "Night Drive".into(),
            "Synth Artist".into(),
            "SoundCloud".into(),
        );
        native.playback_type = PlaybackType::Music;
        native.is_playing = true;
        let playing = native.to_media_track().unwrap();
        assert!(playing.is_playing);
        assert_eq!(player_source(&playing, None), Some("SoundCloud"));
        assert!(
            playing
                .source
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("SoundCloud"))
        );

        native.is_playing = false;
        let native_paused = native.to_media_track().unwrap();
        assert!(!native_paused.is_playing);
        assert_eq!(player_source(&native_paused, None), Some("SoundCloud"));
    }
}

#[cfg(feature = "discord")]
#[test]
fn soundcloud_matches_browser_metadata_and_holds_the_smtc_position() {
    use yapfast_core::activity::{ActivityManager, AppIdentity, MediaTrack};
    use yapfast_core::chat::{ActivityKind, Playing};
    let now = 1_800_000_000_000;
    let rpc = yapfast_discord::activity::activities(&serde_json::json!([{
        "type": 2, "name": "SoundCloud", "details": "Unusually long track…", "state": "Artist",
        "timestamps": {"start": now - 116_000, "end": now + 3_000}, "application_id": "42"
    }]))[0]
        .clone();
    assert_eq!(rpc.kind, ActivityKind::Listening);
    let mut manager = ActivityManager::new();
    manager.live_rpc_app_id = Some("soundcloud".into());
    manager.update_detected_processes(
        vec![AppIdentity {
            id: "soundcloud".into(),
            display_name: "SoundCloud".into(),
            icon_url: None,
            running: true,
            enabled: true,
            priority: 0,
            started_ms: rpc.start,
            details: None,
            state: None,
            party: None,
            large_image: None,
            large_text: None,
            small_image: None,
            small_text: None,
        }],
        now,
    );
    let playing = Playing {
        rpc_timing: None,
        name: "SoundCloud".into(),
        started_ms: rpc.start,
        activity: Some(Arc::new(rpc)),
    };
    let mut track = MediaTrack {
        requires_music_rpc: false,
        title: "Unusually long track title".into(),
        artist: "  Artist ".into(),
        album: String::new(),
        duration_ms: 119_000,
        position_ms: 48_000,
        position_updated_ms: Some(now),
        is_playing: false,
        thumbnail_url: None,
        thumbnail: None,
        url: None,
        source: Some("Chrome".into()),
        ..Default::default()
    };
    manager.set_media_track(Some(track.clone()));
    let row = local_activity_row(&manager, Some(&playing), now + 20_000).unwrap();
    assert_eq!(row.paused_position, 48);
    assert!(row.paused && !row.large_url.is_empty());
    track.artist = "Another artist".into();
    manager.set_media_track(Some(track));
    assert!(
        !local_activity_row(&manager, Some(&playing), now)
            .unwrap()
            .paused
    );
}

/// Saves updated activity rules or custom activity state and refreshes UI preview and presence.
fn changed(adapter: &mut Adapter, window: Option<YapfastWindow>) {
    adapter.layout.write(&adapter.root);
    if let Some(window) = window {
        adapter.layout.apply_custom_games(&window);
        refresh_game_activity(adapter, &window);
        adapter.refresh_own_activity(&window);
        adapter.show_members(&window);
    }
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(any(windows, test))]
fn ensure_listener_once<L, C, E>(
    slot: &mut Option<L>,
    controller_slot: &mut Option<C>,
    start: impl FnOnce() -> Result<(L, C), E>,
) -> Result<bool, E> {
    if slot.is_some() {
        return Ok(false);
    }
    let (listener, controller) = start()?;
    *slot = Some(listener);
    *controller_slot = Some(controller);
    Ok(true)
}

#[cfg(test)]
#[test]
fn smtc_listener_rebinds_without_leaking_and_drops_cleanly() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct MockListener(Arc<AtomicUsize>);
    impl Drop for MockListener {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    let live = Arc::new(AtomicUsize::new(0));
    let mut slot: Option<MockListener> = None;
    let mut controller: Option<()> = None;

    // Repeated window re-creations (e.g. closing to tray and reopening) must keep one live listener.
    for cycle in 0..5 {
        let started = ensure_listener_once(&mut slot, &mut controller, || -> Result<_, ()> {
            live.fetch_add(1, Ordering::SeqCst);
            Ok((MockListener(live.clone()), ()))
        })
        .unwrap();
        assert_eq!(started, cycle == 0);
        assert_eq!(live.load(Ordering::SeqCst), 1);
    }

    // Dropping the adapter releases the single listener cleanly.
    drop(slot);
    let _ = controller;
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[cfg(test)]
#[test]
fn same_media_treats_webview2_to_soundcloud_upgrade_as_same_track() {
    use yapfast_core::activity::MediaTrack;

    let base = MediaTrack {
        title: "Track".into(),
        artist: "Artist".into(),
        album: String::new(),
        source: Some("WebView2".into()),
        ..Default::default()
    };
    let resolved = MediaTrack {
        source: Some("SoundCloud".into()),
        ..base.clone()
    };
    let other_player = MediaTrack {
        source: Some("Spotify".into()),
        ..base.clone()
    };
    let other_track = MediaTrack {
        title: "Other".into(),
        ..resolved.clone()
    };

    assert!(same_media(&base, &resolved));
    assert!(same_media(&resolved, &base));
    assert!(!same_media(&resolved, &other_player));
    assert!(!same_media(&resolved, &other_track));
}

/// How long a game has run, as the account's menu says after "Playing for".
pub(super) fn played_for(elapsed_ms: u64) -> String {
    let minutes = elapsed_ms / 60_000;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    if super::i18n::is_ru() {
        match (hours, minutes) {
            (0, 0) => "меньше минуты".into(),
            (0, minutes) => format!("{minutes} мин"),
            (hours, 0) => format!("{hours} ч"),
            (hours, minutes) => format!("{hours} ч {minutes} мин"),
        }
    } else {
        match (hours, minutes) {
            (0, 0) => "less than a minute".into(),
            (0, minutes) => format!("{minutes} min"),
            (hours, 0) => format!("{hours} hr"),
            (hours, minutes) => format!("{hours} hr {minutes} min"),
        }
    }
}
