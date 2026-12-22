use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn stopping_a_share_clears_only_its_connection_error() {
    let mut state = State {
        error: Some("Lost the stream connection: connection reset".into()),
        ..State::default()
    };
    clear_stopped_share_error(&mut state);
    assert_eq!(state.error, None);

    state.error = Some("Could not switch speakers".into());
    clear_stopped_share_error(&mut state);
    assert_eq!(state.error.as_deref(), Some("Could not switch speakers"));
}

#[test]
fn a_failed_join_shows_the_step_that_failed() {
    let failed =
        anyhow::anyhow!("the voice server didn't answer address discovery, asked 5 times over 5 s");
    assert_eq!(
        join_failed("1", Step::Connecting, failed).to_string(),
        "Couldn't connect to Discord voice: the voice server didn't answer address discovery, \
         asked 5 times over 5 s."
    );
    // The gateway's errors are sentences of their own.
    let failed = anyhow::anyhow!("Discord disconnected while joining voice.");
    assert_eq!(
        join_failed(PRIVATE, Step::Asking, failed).to_string(),
        "Discord disconnected while joining voice."
    );
}

/// Posts to one of the fake Discord's controls.
async fn control(path: &str) -> String {
    let server = yapfast_discord::client::test_server().unwrap();
    let address = server.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: {address}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs testing/fake_discord.ts and YAPFAST_DISCORD_TEST_SERVER"]
async fn a_call_that_cant_connect_says_why() {
    assert!(
        yapfast_discord::client::test_server().is_some(),
        "set YAPFAST_DISCORD_TEST_SERVER to the fake Discord"
    );
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let discord = Discord::start(yapfast_discord::token::load().unwrap()).unwrap();
    let mut online = discord.snapshots();
    tokio::time::timeout(
        Duration::from_secs(10),
        online.wait_for(|snapshot| snapshot.status == Status::Online),
    )
    .await
    .expect("the fake Discord answers")
    .unwrap();
    assert!(
        control("/_control/voice-discovery?off")
            .await
            .contains("ignored")
    );
    let (_commands, mut received) = mpsc::unbounded_channel();
    let (snapshots, _states) = watch::channel(State::default());
    let mut state = State::default();
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        call(
            &discord,
            "1400000000000000100",
            "1400000000000000103",
            &mut state,
            &mut received,
            &snapshots,
            None,
            None,
        ),
    )
    .await;
    control("/_control/voice-discovery").await;
    // What the voice worker puts in the state the UI shows.
    let error = result.expect("the call gave up").unwrap_err().to_string();
    assert!(
        error.starts_with(
            "Couldn't connect to Discord voice: the voice server didn't answer address discovery"
        ),
        "{error}"
    );
}

#[test]
fn fake_deafen_state_transitions_and_wire_self_state() {
    let (ended, _endings) = mpsc::unbounded_channel();
    let hearing = Hearing::new(ended);
    let mut state = State {
        phase: Phase::Connected,
        muted: false,
        deafened: false,
        fake_deafen: false,
        ..State::default()
    };
    assert_eq!(wire_self_state(&state), (false, false, false));

    // Enabling Fake Deafen sends (self_mute: true, self_deaf: true) while local audio stays active.
    apply_fake_deafen_command(&mut state, &hearing, true);
    assert!(state.fake_deafen);
    assert!(!state.deafened);
    assert!(!state.muted);
    assert!(!hearing.is_deafened());
    assert_eq!(wire_self_state(&state), (true, true, false));

    // Real Mute toggle works independently without losing Fake Deafen on Gateway.
    state.muted = true;
    assert!(state.fake_deafen);
    assert_eq!(wire_self_state(&state), (true, true, false));
    state.muted = false;
    assert!(state.fake_deafen);
    assert_eq!(wire_self_state(&state), (true, true, false));

    // Real Deafen(true) clears Fake Deafen and mutes both capture and hearing.
    apply_deafen_command(&mut state, &hearing, true);
    assert!(!state.fake_deafen);
    assert!(state.deafened);
    assert!(state.muted);
    assert!(hearing.is_deafened());
    assert_eq!(wire_self_state(&state), (true, true, false));

    // Switching from real Deafen into Fake Deafen restores hearing without unmuting mic.
    apply_fake_deafen_command(&mut state, &hearing, true);
    assert!(state.fake_deafen);
    assert!(!state.deafened);
    assert!(!hearing.is_deafened());
    assert!(state.muted, "must stay muted to prevent accidental hot mic");
    assert_eq!(wire_self_state(&state), (true, true, false));

    // Disabling Fake Deafen returns honest local state to Gateway.
    state.muted = false;
    apply_fake_deafen_command(&mut state, &hearing, false);
    assert!(!state.fake_deafen);
    assert!(!state.deafened);
    assert!(!hearing.is_deafened());
    assert_eq!(wire_self_state(&state), (false, false, false));
}

#[test]
fn joining_applies_mute_deafen_and_fake_deafen_and_preserves_muted_before_deafen() {
    let (ended, _endings) = mpsc::unbounded_channel();
    let hearing = Hearing::new(ended);
    let mut state = State {
        phase: Phase::Joining,
        muted: true,
        deafened: false,
        fake_deafen: false,
        ..State::default()
    };

    assert!(apply_joining_command(
        &mut state,
        &hearing,
        Command::FakeDeafen(true)
    ));
    assert!(state.fake_deafen);
    assert_eq!(wire_self_state(&state), (true, true, false));

    assert!(apply_joining_command(
        &mut state,
        &hearing,
        Command::DeafenOnJoin { muted_before: true }
    ));
    assert!(state.deafened && state.muted && !state.fake_deafen);
    assert!(state.muted_before_deafen);
    assert!(hearing.is_deafened());

    // Transitioning Deafen -> FakeDeafen preserves `muted_before_deafen`.
    assert!(apply_joining_command(
        &mut state,
        &hearing,
        Command::FakeDeafen(true)
    ));
    assert!(state.fake_deafen && !state.deafened && state.muted);
    assert!(!hearing.is_deafened());
    assert!(state.muted_before_deafen);

    assert!(apply_joining_command(
        &mut state,
        &hearing,
        Command::FakeDeafen(false)
    ));
    assert!(!state.fake_deafen && state.muted);

    assert!(apply_joining_command(
        &mut state,
        &hearing,
        Command::Mute(false)
    ));
    assert!(!state.muted && !state.deafened);
}

#[test]
fn undeafen_restores_microphone_only_when_it_was_unmuted_before_deafen() {
    let (ended, _endings) = mpsc::unbounded_channel();
    let hearing = Hearing::new(ended);

    // 1. Live mic -> deafen -> undeafen asks caller to reopen mic.
    let mut state = State {
        phase: Phase::Connected,
        muted: false,
        deafened: false,
        ..State::default()
    };
    assert!(!apply_deafen_command(&mut state, &hearing, true));
    assert!(state.deafened && state.muted && !state.muted_before_deafen);
    assert!(apply_deafen_command(&mut state, &hearing, false));
    assert!(!state.deafened && !hearing.is_deafened());

    // 2. Muted mic -> deafen -> undeafen keeps mic muted.
    let mut muted_state = State {
        phase: Phase::Connected,
        muted: true,
        deafened: false,
        ..State::default()
    };
    assert!(!apply_deafen_command(&mut muted_state, &hearing, true));
    assert!(muted_state.deafened && muted_state.muted && muted_state.muted_before_deafen);
    assert!(!apply_deafen_command(&mut muted_state, &hearing, false));
    assert!(!muted_state.deafened && muted_state.muted && !hearing.is_deafened());
}

#[test]
fn stream_preview_backoff_respects_retry_after_and_resets_on_ok() {
    let mut backoff = PreviewBackoff::default();
    let t0 = std::time::Instant::now();
    assert!(backoff.can_upload(t0));

    // HTTP 429 with 45s Retry-After blocks uploads until t0 + 45s.
    backoff.note_error(t0, Some(Duration::from_secs(45)));
    assert!(!backoff.can_upload(t0 + Duration::from_secs(10)));
    assert!(!backoff.can_upload(t0 + Duration::from_secs(44)));
    assert!(backoff.can_upload(t0 + Duration::from_secs(45)));

    // Second 429 escalates (at least 2x previous delay, capped at 300s).
    backoff.note_error(t0 + Duration::from_secs(45), Some(Duration::from_secs(10)));
    assert!(!backoff.can_upload(t0 + Duration::from_secs(45 + 89)));
    assert!(backoff.can_upload(t0 + Duration::from_secs(45 + 90)));

    // Successful upload clears cooldown immediately.
    backoff.note_ok();
    assert!(backoff.can_upload(t0 + Duration::from_secs(45)));
}

#[test]
fn reconnect_budget_caps_attempts_and_resets_after_healthy_window() {
    let schedule = [1, 2, 4, 8, 10];
    let mut budget = ReconnectBudget::default();
    let t0 = std::time::Instant::now();

    assert_eq!(
        budget.next_delay(t0, &schedule),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        budget.next_delay(t0 + Duration::from_secs(1), &schedule),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        budget.next_delay(t0 + Duration::from_secs(3), &schedule),
        Some(Duration::from_secs(4))
    );
    assert_eq!(
        budget.next_delay(t0 + Duration::from_secs(7), &schedule),
        Some(Duration::from_secs(8))
    );
    assert_eq!(
        budget.next_delay(t0 + Duration::from_secs(15), &schedule),
        Some(Duration::from_secs(10))
    );
    assert_eq!(
        budget.next_delay(t0 + Duration::from_secs(20), &schedule),
        None
    );

    // Reaching healthy state for >= 60 seconds resets the reconnect budget.
    let mut recovered = ReconnectBudget::default();
    let s0 = std::time::Instant::now();
    assert_eq!(
        recovered.next_delay(s0, &schedule),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        recovered.next_delay(s0 + Duration::from_secs(2), &schedule),
        Some(Duration::from_secs(2))
    );
    recovered.mark_healthy(s0 + Duration::from_secs(5));
    assert_eq!(
        recovered.next_delay(s0 + Duration::from_secs(66), &schedule),
        Some(Duration::from_secs(1))
    );

    // Waiting >= 60 seconds since the last reconnect attempt also resets the schedule.
    assert_eq!(
        recovered.next_delay(s0 + Duration::from_secs(130), &schedule),
        Some(Duration::from_secs(1))
    );
}

#[test]
fn permanent_watch_end_distinguishes_terminal_and_transient_reasons() {
    for reason in ["call_ended", "unauthorized"] {
        assert!(
            is_permanent_watch_end(Some(reason), true, false),
            "{reason} while live"
        );
        assert!(
            is_permanent_watch_end(Some(reason), false, true),
            "{reason} while opening"
        );
    }

    // Temporary Discord RTC server outage is never terminal.
    for (still_live, opening) in [(true, false), (false, false), (false, true)] {
        assert!(
            !is_permanent_watch_end(Some("unavailable"), still_live, opening),
            "unavailable must reconnect (still_live={still_live}, opening={opening})"
        );
    }

    // `user_requested` for a watched stream is non-terminal while still live or opening.
    assert!(!is_permanent_watch_end(Some("user_requested"), true, false));
    assert!(!is_permanent_watch_end(Some("user_requested"), false, true));
    assert!(!is_permanent_watch_end(Some("user_requested"), true, true));
    assert!(is_permanent_watch_end(Some("user_requested"), false, false));

    // `stream_ended` is terminal only once the streamer is no longer live.
    assert!(!is_permanent_watch_end(Some("stream_ended"), true, false));
    assert!(!is_permanent_watch_end(Some("stream_ended"), true, true));
    assert!(is_permanent_watch_end(Some("stream_ended"), false, false));
    assert!(is_permanent_watch_end(Some("stream_ended"), false, true));

    for reason in [None, Some("server_migrating"), Some("connection_lost")] {
        assert!(!is_permanent_watch_end(reason, true, false), "{reason:?}");
        assert!(!is_permanent_watch_end(reason, false, false), "{reason:?}");
    }

    // End-to-end recovery check: transient `unavailable` / live `user_requested` / live `stream_ended`
    // trigger Reconnect while terminal reasons stop immediately.
    let now = std::time::Instant::now();
    for reason in ["unavailable", "user_requested", "stream_ended"] {
        let mut absent = None;
        let mut budget = ReconnectBudget::default();
        let permanent = is_permanent_watch_end(Some(reason), true, false);
        assert!(
            matches!(
                decide_watch_recovery(true, permanent, true, &mut absent, &mut budget, false, now),
                WatchRecovery::Reconnect(_)
            ),
            "{reason} while still_live must schedule reconnect"
        );
    }
    for (reason, still_live) in [
        ("call_ended", true),
        ("unauthorized", true),
        ("stream_ended", false),
    ] {
        let mut absent = None;
        let mut budget = ReconnectBudget::default();
        let permanent = is_permanent_watch_end(Some(reason), still_live, false);
        assert_eq!(
            decide_watch_recovery(
                true,
                permanent,
                still_live,
                &mut absent,
                &mut budget,
                false,
                now
            ),
            WatchRecovery::Stop,
            "{reason} (still_live={still_live}) must stop immediately"
        );
    }
}

#[test]
fn gateway_grace_survives_transient_offline_and_distinguishes_session_recovery() {
    let t0 = tokio::time::Instant::now();
    let mut grace = GatewayGrace::new(Some("sess-1".into()));

    // Transient Offline enters grace instead of ending the call.
    assert_eq!(
        grace.on_snapshot(
            &Status::Offline("Can't reach Discord. Reconnecting...".into()),
            false,
            Some("sess-1"),
            t0,
        ),
        GatewayTransition::EnterGrace
    );
    assert!(grace.is_offline());

    // Connecting while already in grace keeps waiting without resetting.
    assert_eq!(
        grace.on_snapshot(
            &Status::Connecting,
            false,
            Some("sess-1"),
            t0 + Duration::from_secs(3)
        ),
        GatewayTransition::NoChange
    );
    assert!(grace.is_offline());

    // Returning Online with the same session keeps the call and active watches alive.
    assert_eq!(
        grace.on_snapshot(
            &Status::Online,
            false,
            Some("sess-1"),
            t0 + Duration::from_secs(6)
        ),
        GatewayTransition::RecoveredSameSession
    );
    assert!(!grace.is_offline());

    // Returning Online with a new READY session triggers voice rejoin & watch reopen.
    assert_eq!(
        grace.on_snapshot(
            &Status::Offline("Can't reach Discord. Reconnecting...".into()),
            false,
            Some("sess-1"),
            t0 + Duration::from_secs(10),
        ),
        GatewayTransition::EnterGrace
    );
    assert_eq!(
        grace.on_snapshot(
            &Status::Online,
            false,
            Some("sess-2"),
            t0 + Duration::from_secs(15)
        ),
        GatewayTransition::RecoveredNewSession
    );
    assert!(!grace.is_offline());

    // A coalesced Online -> Online session change is also caught.
    assert_eq!(
        grace.on_snapshot(
            &Status::Online,
            false,
            Some("sess-3"),
            t0 + Duration::from_secs(20)
        ),
        GatewayTransition::RecoveredNewSession
    );

    // Fatal Offline exits immediately.
    assert_eq!(
        grace.on_snapshot(
            &Status::Offline("Discord refused the saved login.".into()),
            true,
            None,
            t0 + Duration::from_secs(25),
        ),
        GatewayTransition::FatalOffline
    );
}

#[test]
fn concurrent_watches_survive_gateway_blip_network_degradation_and_voice_state_flicker() {
    let t0 = std::time::Instant::now();
    let mut watch_a_budget = ReconnectBudget::default();
    let mut watch_b_budget = ReconnectBudget::default();
    let mut watch_a_absent = None;
    let mut watch_b_absent = None;

    // 1. Both watches lose transport during a transient Gateway Offline -> both park, neither stops.
    assert_eq!(
        decide_watch_recovery(
            false,
            false,
            false,
            &mut watch_a_absent,
            &mut watch_a_budget,
            false,
            t0
        ),
        WatchRecovery::ParkForGateway
    );
    assert_eq!(
        decide_watch_recovery(
            false,
            false,
            false,
            &mut watch_b_absent,
            &mut watch_b_budget,
            false,
            t0
        ),
        WatchRecovery::ParkForGateway
    );

    // 2. Gateway returns Online; during a 60s+ network degradation watches back off up to 20s
    //    and never permanently drop after 4-5 failures while broadcasters remain live.
    let mut now = t0 + Duration::from_secs(5);
    let mut observed = Vec::new();
    for _ in 0..8 {
        match decide_watch_recovery(
            true,
            false,
            true,
            &mut watch_a_absent,
            &mut watch_a_budget,
            false,
            now,
        ) {
            WatchRecovery::Reconnect(delay) => {
                observed.push(delay.as_secs());
                now += delay;
            }
            other => panic!("watch A must keep reconnecting while live: {other:?}"),
        }
    }
    assert_eq!(observed, [1, 2, 4, 8, 15, 20, 20, 20]);

    // After 60 s healthy, backoff resets back to 1 s.
    watch_a_budget.mark_healthy(now);
    assert_eq!(
        decide_watch_recovery(
            true,
            false,
            true,
            &mut watch_a_absent,
            &mut watch_a_budget,
            false,
            now + Duration::from_secs(61),
        ),
        WatchRecovery::Reconnect(Duration::from_secs(1))
    );

    // 3. Transient voice_state flicker (streamer_live == false briefly) uses grace recheck
    //    instead of immediately killing watch B, then stops once confirmed past STREAMER_ABSENT_GRACE.
    let flicker_start = now + Duration::from_secs(70);
    assert_eq!(
        decide_watch_recovery(
            true,
            false,
            false,
            &mut watch_b_absent,
            &mut watch_b_budget,
            false,
            flicker_start
        ),
        WatchRecovery::Reconnect(STREAMER_ABSENT_RECHECK)
    );
    assert_eq!(
        decide_watch_recovery(
            true,
            false,
            false,
            &mut watch_b_absent,
            &mut watch_b_budget,
            false,
            flicker_start + Duration::from_secs(3),
        ),
        WatchRecovery::Reconnect(STREAMER_ABSENT_RECHECK)
    );
    assert_eq!(
        decide_watch_recovery(
            true,
            false,
            false,
            &mut watch_b_absent,
            &mut watch_b_budget,
            false,
            flicker_start + STREAMER_ABSENT_GRACE,
        ),
        WatchRecovery::Stop
    );

    // 4. Permanent StreamEnded stops immediately with zero grace.
    assert_eq!(
        decide_watch_recovery(
            true,
            true,
            true,
            &mut watch_a_absent,
            &mut watch_a_budget,
            false,
            flicker_start
        ),
        WatchRecovery::Stop
    );
}

#[test]
fn watch_stop_suppresses_errors_when_broadcaster_ends_or_leaves() {
    // Broadcaster stopped streaming or left voice: never surface an error banner.
    assert_eq!(
        watch_stop_error(Some("Lost the stream: connection closed".into()), false),
        None
    );
    assert_eq!(
        watch_stop_error(Some("The stream ended before it started.".into()), false),
        None
    );
    assert_eq!(
        watch_stop_error(Some("The stream is full.".into()), false),
        None
    );

    // Even if voice_state hasn't cleared yet, normal stream-ended/lost-stream notices are silent.
    assert_eq!(
        watch_stop_error(Some("Lost the stream: ice disconnected".into()), true),
        None
    );
    assert_eq!(
        watch_stop_error(Some("The stream ended before it started.".into()), true),
        None
    );
    assert_eq!(
        watch_stop_error(
            Some("The stream was stopped before it started.".into()),
            true
        ),
        None
    );

    // Real access/capacity refusals while the broadcaster is still live are preserved.
    assert_eq!(
        watch_stop_error(Some("The stream is full.".into()), true).as_deref(),
        Some("The stream is full.")
    );
    assert_eq!(
        watch_stop_error(
            Some("You aren't allowed to stream or watch here.".into()),
            true
        )
        .as_deref(),
        Some("You aren't allowed to stream or watch here.")
    );
}

#[test]
fn stream_request_allows_concurrent_adds_and_guards_replace_revision() {
    use crate::frames::Frames;
    use crate::voice::StreamRequest;
    let p = |id: &str, local: bool, streaming: bool| Participant {
        id: id.into(),
        user: id.into(),
        person: id.into(),
        local,
        muted: false,
        deafened: false,
        server_muted: false,
        server_deafened: false,
        speaking: false,
        connected: true,
        problem: None,
        avatar: None,
        color: None,
        streaming,
        video: None,
    };
    let mut state = State {
        phase: Phase::Connected,
        room: Some("room-1".into()),
        stream_revision: 10,
        participants: vec![
            p("me", true, true),
            p("u1", false, true),
            p("u2", false, true),
            p("u3", false, true),
            p("u4", false, true),
            p("u5", false, true),
        ],
        sharing: Some(Sharing {
            phase: SharePhase::Live,
            frames: Arc::new(Frames::create_i420(16, 16).unwrap()),
            viewers: vec![],
        }),
        watching: vec![Watching {
            user: "u1".into(),
            name: "u1".into(),
            opening: false,
            frames: None,
            viewers: vec![],
        }],
        ..State::default()
    };

    // Two additive requests created from the same snapshot both stay valid even after the first opens
    // and an unrelated streamer toggles (bumping stream_revision).
    let req2 = StreamRequest::new(&state, 7, "u2".into()).unwrap();
    let req3 = StreamRequest::new(&state, 7, "u3".into()).unwrap();
    assert!(req2.valid(&state));
    state.stream_revision += 1;
    state.watching.push(Watching {
        user: "u2".into(),
        name: "u2".into(),
        opening: true,
        frames: None,
        viewers: vec![],
    });
    assert!(req2.is_already_watched(&state));
    assert!(!req2.valid(&state));
    // Unrelated revision bump + u2 added must not drop req3!
    state.stream_revision += 1;
    assert!(req3.valid(&state));

    // Own share does not consume one of the 4 remote slots.
    for id in ["u3", "u4"] {
        state.watching.push(Watching {
            user: id.into(),
            name: id.into(),
            opening: false,
            frames: None,
            viewers: vec![],
        });
    }
    assert_eq!(state.watching.len(), 4);
    assert!(state.sharing.is_some());
    let mut replace_req = StreamRequest::new(&state, 7, "u5".into()).unwrap();
    replace_req.replace = Some("u2".into());
    assert!(replace_req.valid(&state));
    // Replacement MUST still reject stale revision.
    state.stream_revision += 1;
    assert!(!replace_req.valid(&state));
}
