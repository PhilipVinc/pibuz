//! What the controller's screen does when someone taps something.
//!
//! Each case below is a bug that reached hardware. They are written against
//! [`ControllerView`] — the phone's screen — rather than against protocol
//! fields, because the screen is what was wrong every time: a spinner that
//! never stopped, a progress bar that blanked, a title one track behind.
//!
//! Every case ends in [`ControllerHarness::assert_invariants`]. That is
//! deliberate: the invariants are shared, so a new rule added there is enforced
//! by every case at once, and a case written for one bug catches the next one
//! for free.

use qbz_models::{Quality, RepeatMode};

use super::controller_harness::{
    ControllerHarness, EngineCall, ReportTick, Transport, BUFFER_STATE_BUFFERING,
};

/// A queue and a duration long enough that positions are unambiguous.
const TRACKS: [u64; 3] = [101, 102, 103];
/// `FakeEngine` reports every synthetic track as four minutes long.
const TRACK_DURATION_MS: u64 = 240_000;

/// Tapping a track in an album: the queue push and the SetState that follows it
/// must leave the screen PLAYING, on that track, with exactly one stream opened.
///
/// The "one stream" half is the load-dedup window (`LOAD_ATTEMPT_DEDUP_WINDOW`).
/// The queue push starts the selection, the cloud's SetState names the same
/// track a moment later, and a renderer that treats the second as a fresh load
/// restarts the track under the user — the "first-track hiccup on album change".
#[tokio::test]
async fn tapping_a_track_starts_it_once_and_settles_the_screen() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;

    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    let streams: Vec<_> = harness
        .engine_calls()
        .into_iter()
        .filter(|call| matches!(call, EngineCall::StartStream { .. }))
        .collect();
    assert_eq!(
        streams,
        vec![EngineCall::StartStream {
            track_id: 101,
            start_secs: 0,
            quality: Quality::UltraHiRes,
        }],
        "one tap must open exactly one stream; timeline:\n{}",
        harness.rendered_timeline()
    );

    harness.report_tick().await;
    assert_eq!(harness.view().transport, Transport::Playing);
    assert_eq!(harness.view().total_ms, Some(TRACK_DURATION_MS));
    harness.assert_invariants();
}

/// Pause, then play, must not blank the progress display.
///
/// The controller reads an explicit `duration: null` as "blank the progress
/// bar", so a renderer that answers a pause with a null duration flicks the
/// elapsed time and total length to `0:00` until its next periodic report. The
/// echo report now states the duration the renderer knows; this asserts it keeps
/// doing so.
#[tokio::test]
async fn pause_and_play_never_blank_the_progress_display() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    harness.advance_playback(30_000);
    harness.report_tick().await;
    assert_eq!(
        harness.view().total_ms,
        Some(TRACK_DURATION_MS),
        "the report tick should have published a track length"
    );

    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;
    harness.controller().tap_play().await;

    // The invariant is the real assertion — it fires on the transition, and
    // names the step that blanked. These two pin the end state as well.
    harness.assert_invariants();
    assert_eq!(harness.view().total_ms, Some(TRACK_DURATION_MS));
    assert_eq!(harness.view().elapsed_ms, Some(30_000));
}

/// A pause from the phone must not drag playback back to an earlier track.
///
/// The controller sends pause as state ONLY — no track, no position. A renderer
/// that falls back to the cloud's last-known `current_track` to decide what to
/// align and load will use a value that is behind the local advance, and the
/// pause lands as a track change. Observed as "pause from iOS made qbz jump back
/// to a previous track".
#[tokio::test]
async fn a_state_only_pause_does_not_rewind_to_an_earlier_track() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    // Move on to the second track, the way a next-tap does.
    harness.controller().tap_next_track(102, Some(103)).await;
    harness.advance_playback(12_000);
    harness.report_tick().await;

    let before = harness.engine_calls().len();
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert_eq!(
        after,
        vec![EngineCall::Pause],
        "a state-only pause must pause and nothing else; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().track_id, 102);
    assert_eq!(harness.view().transport, Transport::Paused);
    harness.assert_invariants();
}

/// Skipping through a queue must leave the phone on the track it skipped to,
/// and a pause must leave it there too (issue #5).
///
/// The renderer's answer to every SetState left out the queue item, and the
/// wire cannot tell a missing field from 0 — the head of the queue. So each skip
/// slid to the next song, flashed back to the first one picked, and slid on
/// again; a pause, which the cloud does not follow with a correction, left the
/// phone on that first song, and play then started it.
#[tokio::test]
async fn skips_and_a_pause_keep_the_screen_on_the_track_that_is_playing() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let items = harness.controller().push_queue(&TRACKS, 0).await;
    harness.controller().tap_track(&items, 0).await;
    harness.report_tick().await;

    harness.let_the_load_windows_expire();
    harness.controller().tap_track(&items, 1).await;
    assert_eq!(
        harness.view().track_id,
        Some(items[1].queue_item_id),
        "the skip must leave the screen on the track skipped to; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.advance_playback(12_000);
    harness.report_tick().await;

    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;
    assert_eq!(
        harness.view().track_id,
        Some(items[1].queue_item_id),
        "a pause must not move the screen; timeline:\n{}",
        harness.rendered_timeline()
    );

    // And after a track the player reached on its own, which no command named.
    harness.controller().tap_play().await;
    harness.advance_gaplessly_to(103);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;
    assert_eq!(
        harness.view().track_id,
        Some(items[2].queue_item_id),
        "a pause after a gapless advance must name the track reached; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// A skip must put the new track's length on screen, not the old one's.
///
/// The renderer's answer to the skip stated the length of the track it had
/// been playing, and it reached the phone after the report that had the right
/// one, so the new song's progress bar ran against the old song's total until
/// the next report (issue #5: 201 s shown for a 221 s track). The lengths here
/// are the three from that log.
#[tokio::test]
async fn a_skip_shows_the_length_of_the_track_skipped_to() {
    let harness = ControllerHarness::new().await;
    harness.the_catalog_says_it_is(101, 201);
    harness.the_catalog_says_it_is(102, 221);
    harness.the_catalog_says_it_is(103, 208);
    harness.become_active_renderer().await;
    let items = harness.controller().push_queue(&TRACKS, 0).await;
    harness.controller().tap_track(&items, 0).await;
    harness.report_tick().await;
    assert_eq!(harness.view().total_ms, Some(201_000));

    harness.let_the_load_windows_expire();
    harness.controller().tap_track(&items, 1).await;
    assert_eq!(
        harness.view().total_ms,
        Some(221_000),
        "the skip must show the length of the track skipped to; timeline:\n{}",
        harness.rendered_timeline()
    );

    harness.report_tick().await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_track(&items, 2).await;
    assert_eq!(harness.view().total_ms, Some(208_000));
    harness.assert_invariants();
}

/// A pause within 1.5 s of a load is IGNORED, on purpose.
///
/// Claiming the render from a peer makes that peer stop its own playback, and
/// the cloud relays the result to us milliseconds after telling us to play —
/// honouring it killed the stream we had just started and left the controller
/// spinning. The window is the price: a user who taps pause immediately after a
/// track starts is not obeyed.
///
/// This is pinned as behaviour rather than left implicit because the window is
/// keyed on wall-clock `Instant`, so it is invisible to every other test here
/// unless they step out of it first.
#[tokio::test]
async fn a_pause_inside_the_handoff_window_is_ignored_as_a_peer_echo() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    // No `let_the_load_windows_expire` — the load just happened.
    harness.controller().tap_pause().await;

    assert!(
        !harness.engine_calls().contains(&EngineCall::Pause),
        "a pause inside the handoff window must not reach the player; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        harness.engine().snapshot().is_playing,
        "the stream we just started must survive the peer's handoff echo"
    );

    // And the very same gesture IS obeyed once the window has passed.
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;
    assert!(harness.engine_calls().contains(&EngineCall::Pause));
    assert!(!harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}

/// Dragging the progress bar on the phone must move the audio thread (#387).
///
/// A seek arrives as a SetState carrying ONLY `current_position` — no
/// playing_state, no track. An earlier echo filter matched exactly that shape
/// and swallowed it, so the cloud's progress bar advanced while the audio stayed
/// put and the controller's bar locked.
#[tokio::test]
async fn dragging_the_progress_bar_moves_the_player() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(10_000);
    harness.report_tick().await;

    harness.controller().drag_seek(90_000).await;

    assert!(
        harness
            .engine_calls()
            .contains(&EngineCall::Seek { position_secs: 90 }),
        "a position-only SetState is a seek, not an echo; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().position, 90);
    harness.assert_invariants();
}

/// The cloud echoes every state report back as a SetState. That echo is not an
/// instruction, and it must reach neither the wire nor the player.
///
/// Both halves matter and they fail separately. Answering the echo with a report
/// is the feedback loop — report, echo, report — that used to lock the session
/// up. ACTING on it is quieter and worse: the echo of a pause report pauses
/// again, the echo of a resume resumes over the user's pause, and none of it
/// shows up as extra traffic.
#[tokio::test]
async fn the_clouds_echo_of_our_own_report_reaches_neither_wire_nor_player() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(5_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    for step in harness.timeline() {
        assert!(
            step.echo_engine_calls.is_empty(),
            "'{}' acted on the cloud's echo — {:?}; timeline:\n{}",
            step.label,
            step.echo_engine_calls,
            harness.rendered_timeline()
        );
        assert!(
            step.reports.len() <= 2,
            "'{}' answered the cloud's echo — {} reports; timeline:\n{}",
            step.label,
            step.reports.len(),
            harness.rendered_timeline()
        );
    }
    harness.assert_invariants();
}

/// Moving the volume slider reaches the player and comes back as exactly one
/// report carrying the level the controller asked for.
#[tokio::test]
async fn the_controllers_volume_reaches_the_player_and_is_reported_once() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    harness.controller().set_volume(64).await;

    assert!(
        harness
            .engine_calls()
            .contains(&EngineCall::SetVolume { pct: 64 }),
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.view().volume, Some(64));

    let volume_reports = harness
        .timeline()
        .iter()
        .flat_map(|step| step.reports.iter())
        .filter(|(message_type, _)| message_type == "MESSAGE_TYPE_RNDR_SRVR_VOLUME_CHANGED")
        .count();
    assert_eq!(
        volume_reports,
        1,
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// A slider drag: the controller sends a SetVolume per step, dozens a second,
/// and each used to get its own VOLUME_CHANGED back — 45 in three seconds on
/// the Pi, until the cloud answered "Message gap too large" and dropped the
/// connection mid-drag. The drag is acknowledged at a pace now, and the level
/// it ends on is the one the screen is left showing.
#[tokio::test]
async fn a_slider_drag_is_acknowledged_at_a_pace_and_ends_on_its_last_level() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.pace_volume_acks(std::time::Duration::from_millis(40));

    for pct in (10..=40).rev() {
        harness.controller().set_volume(pct).await;
    }
    harness.wait(std::time::Duration::from_millis(120)).await;

    let acks: Vec<i64> = harness
        .timeline()
        .iter()
        .flat_map(|step| step.reports.iter())
        .filter(|(message_type, _)| message_type == "MESSAGE_TYPE_RNDR_SRVR_VOLUME_CHANGED")
        .filter_map(|(_, payload)| payload.get("volume").and_then(|v| v.as_i64()))
        .collect();
    assert!(
        acks.len() < 5,
        "a 31-step drag went out as {} volume reports: {acks:?}",
        acks.len()
    );
    assert_eq!(
        acks.last(),
        Some(&10),
        "the last report must be where the drag ended"
    );
    assert_eq!(harness.view().volume, Some(10));
    assert_eq!(
        harness
            .engine_calls()
            .iter()
            .rev()
            .find_map(|call| match call {
                EngineCall::SetVolume { pct } => Some(*pct),
                _ => None,
            }),
        Some(10),
        "every step still reaches the player; the last one must be 10"
    );
    // And the host's own publisher, which reports levels changed on ITS side,
    // must see the controller's level as already shown — or, with the echoes a
    // drag behind, it sent every step a second time as "changed locally".
    assert_eq!(harness.cloud_view_of_our_volume().await.0, Some(10));
    harness.assert_invariants();
}

/// Quick taps: each SetState used to be answered with its own STATE_UPDATED,
/// and with the report loop's ticks queued behind a loading track, 7 and 8 of
/// them left in the same millisecond on a Pi Zero 2 W — until the cloud
/// answered "Message gap too large" and dropped the connection. They go out at
/// a pace now, and the last one sent is the state the taps ended on.
#[tokio::test]
async fn a_burst_of_state_reports_goes_out_at_a_pace_and_ends_on_the_latest() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    let state_reports = |harness: &ControllerHarness| -> Vec<serde_json::Value> {
        harness
            .timeline()
            .iter()
            .flat_map(|step| step.reports.iter())
            .filter(|(message_type, _)| message_type == "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED")
            .map(|(_, payload)| payload.clone())
            .collect()
    };
    let before = state_reports(&harness).len();
    harness.pace_state_reports(std::time::Duration::from_millis(40));

    for _ in 0..4 {
        harness.controller().tap_pause().await;
        harness.controller().tap_play().await;
    }
    harness.wait(std::time::Duration::from_millis(120)).await;

    let sent = state_reports(&harness).split_off(before);
    assert!(
        sent.len() < 5,
        "eight taps went out as {} state reports",
        sent.len()
    );
    assert_eq!(
        sent.last()
            .and_then(|payload| payload.get("playing_state"))
            .and_then(|v| v.as_i64()),
        Some(2),
        "the last report must say playing, where the taps ended: {sent:?}"
    );
}

/// A spinner must be retractable. The renderer reports BUFFERING while a stream
/// fills; if the load then FAILS, the falling edge still has to go out or the
/// controller spins forever on a load that already gave up.
///
/// This asserts the screen model end of it — that a BUFFERING report draws a
/// spinner and a following settled report clears it. The decision of WHEN to
/// send each is the daemon's report loop, which this tier cannot reach; see the
/// harness module docs.
#[tokio::test]
async fn a_spinner_raised_by_a_load_is_cleared_by_the_next_settled_report() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    harness
        .report_tick_as(ReportTick {
            playing_state: 2,
            buffer_state: BUFFER_STATE_BUFFERING,
            position_ms: 0,
            duration_ms: TRACK_DURATION_MS,
        })
        .await;
    assert_eq!(harness.view().transport, Transport::Buffering);

    harness.advance_playback(2_000);
    harness.report_tick().await;
    assert_eq!(
        harness.view().transport,
        Transport::Playing,
        "the spinner must clear on the next settled report; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// A pause after a GAPLESS advance must not drag playback back to the track the
/// cloud still thinks is playing.
///
/// This is the sharp version of the case above. A gapless hand-off happens
/// inside the player — no command, no report — so for as long as it takes the
/// next report to go out, the cloud's `current_track` names the PREVIOUS track.
/// A state-only pause arriving in that gap carries no track of its own; a
/// renderer that fills the blank from the cloud's stale view aligns the cursor
/// and loads the track that just finished, and the user, who pressed pause,
/// gets the previous song instead.
#[tokio::test]
async fn a_pause_during_a_gapless_advance_does_not_drag_playback_backwards() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    // The player runs out the first track and starts the second on its own. The
    // cloud has not been told; its current_track is still 101.
    harness.advance_gaplessly_to(102);
    harness.advance_playback(3_000);

    let before = harness.engine_calls().len();
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert_eq!(
        after,
        vec![EngineCall::Pause],
        "a pause must never reload the track the cloud is stale on; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.engine().snapshot().track_id,
        102,
        "the audible track must survive the pause"
    );
    harness.assert_invariants();
}

/// The same gap, in the direction that hurts: the previous track ran to its
/// END, so the cloud's cached position is near four minutes. A pause tapped
/// before the driver's track-change report lands must not throw the NEW track
/// to 3:20.
#[tokio::test]
async fn a_pause_during_a_gapless_advance_does_not_jump_to_the_previous_tracks_position() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    // Run the first track almost out and let the cloud hear about it.
    harness.advance_playback(200_000);
    harness.report_tick().await;
    assert_eq!(harness.view().elapsed_ms, Some(200_000));

    // The player rolls into the next track on its own.
    harness.advance_gaplessly_to(102);

    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    assert!(
        !harness
            .engine_calls()
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "a pause must not seek at all here; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.engine().snapshot().position,
        0,
        "the new track must still be at its start"
    );
    harness.assert_invariants();
}

/// Every renderer report must quote the queue version the cloud last announced.
///
/// The cloud rejects a report whose `queue_version_ref` is behind its own — the
/// renderer's answer is dropped on the floor, and the controller waits for a
/// state that never comes. So the version has to track the queue, not the
/// session: a push bumps it, and the reports that follow must say so.
#[tokio::test]
async fn reports_quote_the_queue_version_the_cloud_last_announced() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    let announced = harness.queue_snapshot().await.version;
    harness.advance_playback(4_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    for step in harness.timeline() {
        for (message_type, payload) in &step.reports {
            let quoted = payload
                .get("queue_version")
                .and_then(|version| {
                    Some((
                        version.get("major")?.as_u64()?,
                        version.get("minor")?.as_u64()?,
                    ))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "'{}' sent {message_type} with no queue_version; timeline:\n{}",
                        step.label,
                        harness.rendered_timeline()
                    )
                });
            assert_eq!(
                quoted,
                (announced.major, announced.minor),
                "'{}' quoted a stale queue version on {message_type}; timeline:\n{}",
                step.label,
                harness.rendered_timeline()
            );
        }
    }

    // And the app's own renderer view agrees with the screen.
    let renderer = harness.renderer_state().await;
    assert_eq!(renderer.playing_state, Some(3));
    assert_eq!(renderer.current_duration_ms, Some(TRACK_DURATION_MS));
    assert_eq!(
        renderer.current_track.map(|item| item.track_id),
        Some(101),
        "the app must still believe it is on the track it started"
    );
    harness.assert_invariants();
}

/// Taking the render back from a peer must not resume OUR old track.
///
/// At `SetActive` time the renderer state still describes what this device last
/// played; the cloud has not yet said where the session actually is, and while
/// the peer held the render it may have moved on. A renderer that loads from
/// that view takes the render back onto the wrong song — observed as 77 seconds
/// into a track the peer was not even playing. `SetActive` flips the flag and
/// nothing else; the authoritative `SetState` follows a few hundred ms later and
/// starts the real track at the real position.
#[tokio::test]
async fn taking_the_render_back_waits_for_the_cloud_before_loading() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(45_000);

    // The phone grabs the render and plays something else entirely.
    harness.peer_takes_the_render().await;

    let before = harness.engine_calls().len();
    harness.controller().take_renderer().await;
    let on_set_active: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        on_set_active.is_empty(),
        "SetActive must touch the player not at all; it did {on_set_active:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );

    // Now the cloud says where the session really is.
    harness.controller().tap_next_track(777, None).await;
    assert_eq!(
        harness.engine().snapshot().track_id,
        777,
        "the takeback must land on the cloud's track, not ours; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        harness.engine().snapshot().is_playing,
        "a takeback onto torn-down audio must reload, not bare-resume"
    );
    harness.assert_invariants();
}

// ======================================================== queue and cursor

/// The queue the controller pushed must arrive at the player intact, with the
/// cursor on the track the user picked.
///
/// Materialization is what turns the cloud's list of ids into the player's own
/// queue. Skip it and the audio still starts — the SetState that follows loads
/// the track by itself — so the failure is silent: the right song plays out of
/// an empty queue, and the next track never comes.
#[tokio::test]
async fn a_pushed_queue_arrives_at_the_player_with_the_cursor_on_the_selection() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 1).await;

    let (queue, cursor) = harness.player_queue();
    assert_eq!(
        queue,
        TRACKS.to_vec(),
        "the player must hold the queue the controller pushed; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        cursor,
        Some(102),
        "the cursor must name the track the user picked; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_player_queue_matches_the_cloud();
    harness.assert_invariants();
}

/// The same queue pushed twice is materialized once.
///
/// The cloud re-announces the queue on reconnects and on unrelated edits.
/// Rebuilding the player's queue each time tears down the cursor and, with it,
/// whatever was playing.
#[tokio::test]
async fn an_identical_queue_push_is_not_materialized_twice() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let items = harness.controller().push_queue(&TRACKS, 0).await;
    harness.controller().tap_track(&items, 0).await;
    harness.let_the_load_windows_expire();

    let before = harness.engine_calls().len();
    harness.controller().announce_queue(&items, 0).await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        !after.iter().any(|call| matches!(
            call,
            EngineCall::SetQueue { .. } | EngineCall::SetQueueWithOrder { .. }
        )),
        "an identical push must not rebuild the queue; it did {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.player_queue().1, Some(101));
    harness.assert_player_queue_matches_the_cloud();
    harness.assert_invariants();
}

/// When the cloud names a track, the player's CURSOR follows it — not just the
/// audio. The cursor is what names the now-playing title in `pibuz status` and
/// in the moOde overlay, so a cursor left behind shows one song's title over
/// another song's audio.
#[tokio::test]
async fn the_cursor_follows_the_track_the_cloud_names() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.let_the_load_windows_expire();

    harness.controller().tap_next_track(103, None).await;

    assert_eq!(
        harness.player_queue().1,
        Some(103),
        "the cursor must land on the track the cloud named; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().track_id, 103);
    harness.assert_invariants();
}

// ============================================================ load dedup

/// The cloud re-emitting a SetState for the track already playing must not
/// restart it.
///
/// It re-emits routinely — a next_track correction, a queue_item_id refresh —
/// and re-states `current_position` as 0 each time. Reloading on every one of
/// those is the "first track hiccups on album change" and "needs several taps"
/// report.
#[tokio::test]
async fn the_cloud_re_emitting_the_current_state_does_not_restart_the_track() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(40_000);
    harness.let_the_load_windows_expire();

    let before = harness.engine_calls().len();
    harness.controller().reemits_the_current_state(101, 0).await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        !after
            .iter()
            .any(|call| matches!(call, EngineCall::StartStream { .. })),
        "a re-emitted state must not reload the track; it did {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.engine().snapshot().position,
        40,
        "and it must not drag the clock back to zero either"
    );
    harness.assert_invariants();
}

// ================================================================= volume

/// A volume-up key is a RELATIVE step. The report that goes back must state the
/// ABSOLUTE level it landed on, because that is the number the controller draws
/// on its slider — it does not track the arithmetic itself.
#[tokio::test]
async fn a_relative_volume_step_is_reported_as_the_absolute_level() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    harness.controller().set_volume(40).await;
    harness.controller().nudge_volume(15).await;

    assert!(
        harness
            .engine_calls()
            .contains(&EngineCall::SetVolume { pct: 55 }),
        "the relative step must reach the player as an absolute level; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.view().volume,
        Some(55),
        "and the slider must show 55, not the +15; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// Mute silences the player and says so; unmute puts the level back where it
/// was. A renderer that mutes without restoring leaves the controller showing a
/// level nobody can hear.
#[tokio::test]
async fn muting_and_unmuting_round_trips_the_level() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.controller().set_volume(70).await;

    harness.controller().set_muted(true).await;
    assert_eq!(
        harness.engine_calls().last(),
        Some(&EngineCall::SetMuted { muted: true }),
        "mute must reach the engine as a mute, not as a level of 0 — the host \
         has its own mute to keep in step; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().volume, 0.0, "mute must silence");
    assert_eq!(harness.view().muted, Some(true));
    assert_eq!(harness.view().volume, Some(70), "the slider stays put");

    harness.controller().set_muted(false).await;
    assert_eq!(
        harness.engine_calls().last(),
        Some(&EngineCall::SetMuted { muted: false }),
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.engine().snapshot().volume,
        0.7,
        "unmute must restore the level the controller still shows"
    );
    assert_eq!(harness.view().muted, Some(false));
    harness.assert_invariants();
}

// ======================================= the window where the audio thread lags

/// A SetState naming a track the audio thread has not reached yet must not be
/// seeked.
///
/// This is the ordinary shape of an album change: the push starts track 0, and
/// the cloud's SetState for that same track lands while the stream is still
/// filling. The player therefore still reports the PREVIOUS track, at the
/// previous track's clock, and the frame's `current_position: 0` refers to
/// neither. Acting on it cost 140 ms of dead air and a PCM stop+prepare at the
/// top of every freshly started track — the faint click on each one.
#[tokio::test]
async fn a_setstate_for_a_track_the_audio_thread_has_not_reached_does_not_seek() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(62_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    // From here a stream opens but stays inaudible until we say so.
    harness.make_the_audio_thread_lag();
    harness.controller().tap_next_track(102, Some(103)).await;

    assert!(
        !harness
            .engine_calls()
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "the outgoing track's clock must not be seeked on the incoming track's \
         frame; timeline:\n{}",
        harness.rendered_timeline()
    );

    harness.audio_thread_catches_up();
    assert_eq!(harness.engine().snapshot().track_id, 102);
    assert_eq!(
        harness.engine().snapshot().position,
        0,
        "the new track must start at its beginning"
    );
    harness.assert_invariants();
}

/// A takeback loads the peer's track AT the peer's position. Having done so, it
/// must not also seek there.
///
/// The stream already begins at that offset — it waits for the buffer and
/// pre-skips — so a seek behind it is pure waste, and worse than waste: it is
/// either dropped for being past the buffered watermark, or it lands later and
/// rebuilds the engine, re-running the whole multi-second sample skip.
#[tokio::test]
async fn a_takeback_load_at_a_position_is_not_seeked_on_top_of() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.peer_takes_the_render().await;
    harness.let_the_load_windows_expire();

    // The peer is 77 s into a track of its own; the audio thread will need a
    // moment to get there.
    harness.make_the_audio_thread_lag();
    harness.controller().take_renderer().await;
    harness.controller().resume_at(202, 77_000).await;

    let seeks: Vec<_> = harness
        .engine_calls()
        .into_iter()
        .filter(|call| matches!(call, EngineCall::Seek { .. }))
        .collect();
    assert!(
        seeks.is_empty(),
        "the load already started at the offset; it was seeked anyway: {seeks:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        harness.engine_calls().contains(&EngineCall::StartStream {
            track_id: 202,
            start_secs: 77,
            quality: Quality::UltraHiRes,
        }),
        "the takeback must stream from the peer's position, not from zero; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.audio_thread_catches_up();
    assert_eq!(harness.engine().snapshot().position, 77);
    harness.assert_invariants();
}

/// A track change that states no position starts the new track at ZERO.
///
/// The cloud does send this shape. The position blank must stay blank — filling
/// it in from the cached renderer state starts the new track wherever the
/// previous one had got to.
#[tokio::test]
async fn a_track_change_without_a_position_starts_at_the_beginning() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(96_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    harness
        .controller()
        .tap_next_track_without_a_position(102, Some(103))
        .await;

    assert!(
        harness.engine_calls().contains(&EngineCall::StartStream {
            track_id: 102,
            start_secs: 0,
            quality: Quality::UltraHiRes,
        }),
        "a new track with no stated position starts at 0, not at the previous \
         track's 96 s; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().position, 0);
    harness.assert_invariants();
}

/// A resume while the cloud's position trails the player by a second must not
/// seek.
///
/// The cloud only hears from the renderer every ~1.8 s, so its cached position
/// is ALWAYS a little behind. A resume whose blank position is filled in from
/// that cache would therefore drag the clock back by a second every single
/// time — an audible stutter on every play tap. The `> 2 s` margin exists for
/// exactly this, and shrinking it is not a harmless tightening.
#[tokio::test]
async fn a_resume_does_not_seek_on_the_ordinary_report_lag() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    // The cloud last heard 30 s...
    harness.advance_playback(30_000);
    harness.report_tick().await;
    // ...and the player has moved on by one report period since.
    harness.advance_playback(1_800);
    harness.let_the_load_windows_expire();

    harness.controller().tap_pause().await;
    harness.controller().tap_play().await;

    assert!(
        !harness
            .engine_calls()
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "an ordinary report lag is not a seek; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().position, 31);
    harness.assert_invariants();
}

/// A state-only resume onto torn-down audio must RELOAD, not bare-resume.
///
/// After a hand-off the player still remembers the track id but holds no audio,
/// so a plain resume dies in the audio thread with "cannot resume - no audio
/// data available" — while the cloud goes on reporting paused 0:00 to the
/// controller forever. Deciding on the track id alone is what misses it; the
/// question is whether there is anything loaded.
#[tokio::test]
async fn a_resume_onto_torn_down_audio_reloads_instead_of_dying_quietly() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(20_000);
    harness.report_tick().await;

    // The peer takes the render, which tears our audio down but leaves the
    // track id in place; then it hands the render straight back.
    harness.peer_takes_the_render().await;
    harness.let_the_load_windows_expire();
    harness.controller().take_renderer().await;

    let before = harness.engine_calls().len();
    harness.make_the_audio_thread_lag();
    harness.controller().tap_play().await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        after
            .iter()
            .any(|call| matches!(call, EngineCall::StartStream { .. })),
        "a resume with no audio loaded must reload; it did {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    // And the cold load already began at the cached position, so nothing may
    // seek on top of it: a seek there is either dropped for being past the
    // buffered watermark, or lands later and rebuilds the engine, re-running the
    // whole multi-second sample skip.
    assert!(
        !after
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "the cold load started at the cached position; it was seeked anyway: {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );

    harness.audio_thread_catches_up();
    assert!(
        harness.engine().snapshot().is_playing,
        "and it must actually be playing afterwards"
    );
    harness.assert_invariants();
}

/// The last track played to its end and the listener taps play. The player
/// still holds that track's audio, so `has_loaded_audio` says yes, and a plain
/// resume reaches an engine with nothing left in it: the audio thread logs
/// "resume ignored, the track has already ended" and the tap is gone. Seen on
/// the Pi after a cast onto a queue the phone had played out: play did
/// nothing, until a track was tapped by hand.
///
/// Only a tap on PLAY may restart it. A frame with no playing state of its
/// own — a seek — has one filled in from the last command, which is the
/// PLAYING that started the track; restarting on that would start playback
/// from a drag on a screen that shows the track paused at its end.
#[tokio::test]
async fn play_after_the_last_track_ran_out_starts_it_again() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 2).await;
    harness.advance_playback(TRACK_DURATION_MS);
    harness.the_track_runs_out();
    harness.let_the_load_windows_expire();
    harness.report_tick().await;

    let before = harness.engine_calls().len();
    harness.controller().drag_seek(60_000).await;
    let seek: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        !seek
            .iter()
            .any(|call| matches!(call, EngineCall::StartStream { .. })),
        "a seek is not a play, yet the ended track restarted: {seek:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    harness.the_track_runs_out();

    let before = harness.engine_calls().len();
    harness.controller().tap_play().await;
    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        after.iter().any(|call| matches!(
            call,
            EngineCall::StartStream { track_id, start_secs: 0, .. } if *track_id == TRACKS[2]
        )),
        "play after the track ran out must start it again from the top; it did \
         {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        harness.engine().snapshot().is_playing,
        "and it must actually be playing afterwards"
    );
    harness.assert_invariants();
}

/// The queue plays out. The Qobuz apps put the FIRST track up, paused, so
/// play starts the queue again — and so does the daemon now: it rewinds the
/// cursor and reports that track at 0:00. A state-only play must then start
/// it, not the track that ended: the cached current track only follows the
/// cloud's commands, and the last command named the last track. Seen on the
/// Pi: play after the end did nothing useful, and the phone took playback
/// back to itself.
#[tokio::test]
async fn play_after_the_queue_played_out_starts_it_from_the_first_track() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 2).await;
    harness.advance_playback(TRACK_DURATION_MS);
    harness.let_the_load_windows_expire();
    harness
        .the_queue_plays_out_and_rests_on_its_first_track()
        .await;

    let before = harness.engine_calls().len();
    harness.controller().tap_play().await;
    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        after.iter().any(|call| matches!(
            call,
            EngineCall::StartStream { track_id, start_secs: 0, .. } if *track_id == TRACKS[0]
        )),
        "play on a played-out queue must start its first track from the top; it did \
         {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}

/// The cloud re-emitting a SetState WHILE THE LOAD IS STILL IN FLIGHT must not
/// start a second stream.
///
/// This is the same re-emission as above, in the window where it actually
/// hurts. The audio thread has not adopted the new track yet, so a check on
/// "what is the player playing" still answers with the OUTGOING track and reads
/// as "not loaded" — which is why the dedup is keyed on the load ATTEMPT
/// instead. Getting this wrong tore the stream down and reopened it, mid-fill,
/// on every routine re-emission.
#[tokio::test]
async fn a_re_emitted_state_during_a_load_does_not_open_a_second_stream() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(62_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    // Track 102 starts loading; nothing is audible yet, so the player still
    // reports 101 at 62 s.
    harness.make_the_audio_thread_lag();
    harness.controller().tap_next_track(102, Some(103)).await;
    let after_first_load = harness.engine_calls().len();

    // The cloud restates the same track mid-load — a next_track correction.
    harness
        .controller()
        .reemits_the_current_state(102, 2000)
        .await;

    let after: Vec<_> = harness
        .engine_calls()
        .into_iter()
        .skip(after_first_load)
        .collect();
    assert!(
        !after
            .iter()
            .any(|call| matches!(call, EngineCall::StartStream { .. })),
        "the re-emission opened a second stream mid-fill: {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        !after
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "and it must not seek the OUTGOING track to the incoming track's 0 \
         either — that is the click at the top of every fresh track: {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );

    harness.audio_thread_catches_up();
    assert_eq!(harness.engine().snapshot().track_id, 102);
    assert_eq!(harness.engine().snapshot().position, 0);
    harness.assert_invariants();
}

/// A skip whose stream takes longer to open than the dedup window, while the
/// outgoing track runs out, must open that stream ONCE.
///
/// Seen on the Pi (track 443926715): the CDN took 5.4 s to answer the first
/// range, the track being skipped away from ended in the meantime, and the same
/// SetState then read "PLAYING on an ended track" as a play on a dead engine
/// and cold-started the new track a second time. Neither guard in the
/// cold-start load caught it: the player still named the outgoing track, and
/// the load it was a copy of was now more than 5 s old. The first stream was
/// "superseded after 0ms buffer wait", the second paid the 5 s probe again, and
/// the skip took 11.5 s to answer instead of about 6.
#[tokio::test]
async fn a_skip_whose_load_outlasts_the_outgoing_track_opens_one_stream() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(TRACK_DURATION_MS - 2_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    harness.make_the_audio_thread_lag();
    harness.the_next_stream_outlasts_the_load_windows_and_the_outgoing_track();
    let before = harness.engine_calls().len();
    harness.controller().tap_next_track(102, Some(103)).await;
    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    let streams: Vec<_> = after
        .iter()
        .filter(|call| matches!(call, EngineCall::StartStream { .. }))
        .collect();
    assert!(
        matches!(
            streams.as_slice(),
            [EngineCall::StartStream {
                track_id: 102,
                start_secs: 0,
                ..
            }]
        ),
        "the skip must open exactly one stream, for 102 at 0 s; it opened \
         {streams:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );

    harness.audio_thread_catches_up();
    assert_eq!(harness.engine().snapshot().track_id, 102);
    assert!(harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}

// ====================================================== modes the cloud owns

/// Repeat mode from the controller reaches the player, with the right meaning.
///
/// The wire values are 1 = off, 2 = repeat one, 3 = repeat all, and a renderer
/// that maps them by position rather than by value turns "repeat all" into
/// "repeat one" — the queue plays one song forever and the user cannot see why.
#[tokio::test]
async fn the_controllers_repeat_mode_reaches_the_player_with_its_meaning_intact() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    harness.controller().set_loop_mode(3).await;
    assert!(
        harness.engine_calls().contains(&EngineCall::SetRepeatMode {
            mode: RepeatMode::All
        }),
        "loop_mode 3 is repeat-ALL; timeline:\n{}",
        harness.rendered_timeline()
    );

    harness.controller().set_loop_mode(2).await;
    assert_eq!(
        harness.engine_calls().last(),
        Some(&EngineCall::SetRepeatMode {
            mode: RepeatMode::One
        }),
        "loop_mode 2 is repeat-ONE; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// Tapping shuffle flips the FLAG and nothing else.
///
/// QConnect is WS-authoritative for queue order: the cloud decides what the
/// shuffled order is and sends it separately. A renderer that reaches for the
/// order-generating call here invents its own random order, and the phone and
/// the speakers then disagree about what plays next for the rest of the
/// session.
#[tokio::test]
async fn tapping_shuffle_flips_the_flag_without_inventing_an_order() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    let before = harness.engine_calls().len();
    harness.controller().set_shuffle(true).await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert_eq!(
        after,
        vec![EngineCall::SetShuffleFlag { enabled: true }],
        "shuffle must set the flag alone — anything that generates a local \
         order diverges from the cloud for good; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        !after
            .iter()
            .any(|call| matches!(call, EngineCall::SetShuffleWithLocalOrder { .. })),
        "the order-generating call must never be reached from here"
    );
    harness.assert_invariants();
}

/// The quality ceiling the controller announces is the quality the stream is
/// opened at.
///
/// This is the one setting on this path with no audible failure mode. If the
/// ceiling is dropped and the stream defaults to the top, everything works —
/// music plays, the screen is right — and a user who chose CD quality to spare
/// a metered connection silently gets Hi-Res. If it is dropped the other way,
/// a Hi-Res subscriber silently gets MP3. Neither shows up anywhere except the
/// bandwidth bill and the sound.
#[tokio::test]
async fn the_announced_quality_ceiling_is_what_the_stream_opens_at() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;

    // The controller announces CD quality before naming a track, as it does on
    // join.
    harness.controller().set_max_audio_quality(2).await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;

    assert!(
        harness.engine_calls().contains(&EngineCall::StartStream {
            track_id: 101,
            start_secs: 0,
            quality: Quality::Lossless,
        }),
        "a stated ceiling of CD must open a CD stream, not the default top; \
         timeline:\n{}",
        harness.rendered_timeline()
    );

    // Raising the ceiling applies to the next track, not retroactively.
    harness.controller().set_max_audio_quality(4).await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_next_track(102, Some(103)).await;

    assert!(
        harness.engine_calls().contains(&EngineCall::StartStream {
            track_id: 102,
            start_secs: 0,
            quality: Quality::UltraHiRes,
        }),
        "the raised ceiling must reach the next stream; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

// ================================================ the same intent, three ways

/// "Play track 101 from the start" reaches this renderer by at least three
/// different routes, and all three must end in the same place.
///
/// The cloud does not have one way of saying things. A tap in an album is a
/// queue push followed by a SetState; a takeback is a SetActive followed by a
/// SetState; a track change inside an existing queue is a bare SetState. The
/// renderer's job is to end up playing the same track at the same position
/// whichever arrives, and the screen has to agree — but each route runs through
/// a different arm of the orchestration, so "it works" on one says nothing about
/// the others. Every bug in this file was a bug on exactly one route.
#[tokio::test]
async fn the_same_intent_lands_the_same_way_whichever_route_it_arrives_by() {
    /// What both the speakers and the screen ended up showing.
    async fn outcome(harness: &ControllerHarness) -> (u64, u64, bool, Transport, Option<u64>) {
        harness.report_tick().await;
        let player = harness.engine().snapshot();
        (
            player.track_id,
            player.position,
            player.is_playing,
            harness.view().transport,
            harness.view().total_ms,
        )
    }

    // Route 1: tap a track in an album — queue push, then SetState.
    let by_tapping_an_album = {
        let harness = ControllerHarness::new().await;
        harness.become_active_renderer().await;
        harness.controller().push_queue_and_play(&TRACKS, 0).await;
        let out = outcome(&harness).await;
        harness.assert_invariants();
        out
    };

    // Route 2: take the render from a peer — SetActive, then the cloud's
    // authoritative SetState.
    let by_taking_the_render = {
        let harness = ControllerHarness::new().await;
        harness.become_active_renderer().await;
        harness.controller().push_queue(&TRACKS, 0).await;
        harness.peer_takes_the_render().await;
        harness.let_the_load_windows_expire();
        harness.controller().take_renderer().await;
        harness.controller().resume_at(101, 0).await;
        let out = outcome(&harness).await;
        harness.assert_invariants();
        out
    };

    // Route 3: a bare SetState inside a queue the renderer already holds.
    let by_a_bare_setstate = {
        let harness = ControllerHarness::new().await;
        harness.become_active_renderer().await;
        harness.controller().push_queue(&TRACKS, 0).await;
        harness.let_the_load_windows_expire();
        harness.controller().tap_next_track(101, Some(102)).await;
        let out = outcome(&harness).await;
        harness.assert_invariants();
        out
    };

    assert_eq!(
        by_tapping_an_album, by_taking_the_render,
        "tapping an album and taking the render must land identically"
    );
    assert_eq!(
        by_tapping_an_album, by_a_bare_setstate,
        "tapping an album and a bare SetState must land identically"
    );
    assert_eq!(
        by_tapping_an_album,
        (101, 0, true, Transport::Playing, Some(TRACK_DURATION_MS)),
        "and all three must land on track 101, playing, at its start"
    );
}

/// A release with exactly ONE track must play, and must be named on the wire by
/// the id the cloud's own queue uses for it: 0, not the placeholder.
///
/// The cloud mints the head of a freshly-pushed queue with the track's catalog
/// id where the queue item id belongs, and the renderer has to answer 0 there.
/// Whether the head IS a placeholder was decided by looking for a LATER item
/// with a smaller id — a test a queue of one can never pass, because it has no
/// later item. So a single release reported its catalog id as the queue item id,
/// the controller could not match that against any row of the queue it holds,
/// and the play button spun forever with the renderer sitting paused
/// ("Blister Sunrise" by M83).
#[tokio::test]
async fn a_one_track_release_plays_and_names_its_item_the_way_the_cloud_does() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;

    harness
        .controller()
        .push_fresh_release_and_play(&TRACKS[..1], 0)
        .await;
    harness.report_tick().await;

    assert_eq!(
        harness.view().transport,
        Transport::Playing,
        "a one-track release must start; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(
        harness.view().track_id,
        Some(0),
        "the placeholder head must be reported as queue item 0, not as its \
         catalog id; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// The same release with a second track behind it — the case that always
/// worked, pinned so a fix for the one-track queue cannot be a special case that
/// drifts away from it.
#[tokio::test]
async fn a_multi_track_release_names_its_placeholder_head_the_same_way() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;

    harness
        .controller()
        .push_fresh_release_and_play(&TRACKS, 0)
        .await;
    harness.report_tick().await;

    assert_eq!(harness.view().transport, Transport::Playing);
    assert_eq!(
        harness.view().track_id,
        Some(0),
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

/// Issue #2: a cast arrives while another player holds the DAC, and the load
/// gives up. The phone must end up on THAT track, paused — not "playing" over
/// silence, not back on the previous track — and a tap on play must try the
/// device again rather than resume audio that was never loaded.
#[tokio::test]
async fn a_load_that_cannot_open_the_device_is_paused_and_play_retries_it() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(20_000);
    harness.report_tick().await;

    harness.let_the_load_windows_expire();
    harness.make_the_audio_thread_lag();
    harness
        .controller()
        .tap_next_track(TRACKS[1], Some(TRACKS[2]))
        .await;
    harness.the_pending_load_fails();
    harness.report_tick().await;

    let view = harness.view();
    assert_eq!(
        view.transport,
        Transport::Paused,
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    // The screen names a queue ITEM; find the one the failed track sits in.
    let failed_item = harness
        .queue_snapshot()
        .await
        .queue_items
        .iter()
        .find(|item| item.track_id == TRACKS[1])
        .map(|item| item.queue_item_id);
    assert!(
        failed_item.is_some(),
        "the failed track is not in the cloud queue"
    );
    assert_eq!(
        view.track_id, failed_item,
        "the screen left the failed track"
    );

    let before = harness.engine_calls().len();
    harness.let_the_load_windows_expire();
    harness.controller().tap_play().await;
    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        after.iter().any(|call| matches!(
            call,
            EngineCall::StartStream { track_id, .. } if *track_id == TRACKS[1]
        )),
        "play after a failed load must open the stream again; it did {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    harness.audio_thread_catches_up();
    assert!(harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}

/// A load that failed is not a load in flight. The dedup window exists so the
/// cloud's echo of a SetState does not start the same track twice; it was
/// recorded before the load and kept when the load failed, so for 5 s a
/// listener's retry of that very track was taken for the echo and dropped:
/// tapping it again after the error did nothing. (The box carries on with the
/// track it had, so the retry is the same tap again, not play.)
#[tokio::test]
async fn a_retry_right_after_a_failed_load_loads_again() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(20_000);
    harness.report_tick().await;

    harness.let_the_load_windows_expire();
    harness.the_next_stream_fails("resolve stream url: a network blip");
    harness
        .controller()
        .tap_next_track(TRACKS[1], Some(TRACKS[2]))
        .await;

    // No `let_the_load_windows_expire` here: the retry is inside the window.
    let before = harness.engine_calls().len();
    harness
        .controller()
        .tap_next_track(TRACKS[1], Some(TRACKS[2]))
        .await;
    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert!(
        after.iter().any(|call| matches!(
            call,
            EngineCall::StartStream { track_id, .. } if *track_id == TRACKS[1]
        )),
        "a retry inside the dedup window must load the failed track again; \
         it did {after:?}\ntimeline:\n{}",
        harness.rendered_timeline()
    );
    harness.audio_thread_catches_up();
    assert!(harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}

/// A load that fails before it opens — the stream URL would not resolve, say,
/// because the track lost its rights — must be handed to the host by name, so
/// the daemon can send the session a `PlaybackError` for THAT track the way
/// the official renderer does. Only the failed track: the one before it
/// loaded fine and must not be reported.
#[tokio::test]
async fn a_load_that_fails_to_resolve_is_handed_to_the_host_by_track() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(20_000);
    harness.report_tick().await;

    harness.let_the_load_windows_expire();
    harness.the_next_stream_fails("resolve stream url: Track is not streamable");
    harness
        .controller()
        .tap_next_track(TRACKS[1], Some(TRACKS[2]))
        .await;

    let failed: Vec<u64> = harness
        .engine_calls()
        .into_iter()
        .filter_map(|call| match call {
            EngineCall::LoadFailed { track_id } => Some(track_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        failed,
        vec![TRACKS[1]],
        "timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.assert_invariants();
}

// ======================================================== a whole library

/// A favourites library played from "Tracks": the queue the controller pushes
/// is the entire library, in order.
fn library(len: u64) -> Vec<u64> {
    (1..=len).map(|n| 700_000 + n).collect()
}

/// The library in issue #5.
const LIBRARY_LEN: u64 = 2_000;

/// What one `track/getList` call can answer.
const ONE_ROUND_TRIP: usize = 50;

/// Tapping a track in a 2,000-track library starts it after one catalog round
/// trip, not forty.
///
/// The renderer used to look up every track in a pushed queue before it would
/// play anything: forty `track/getList` calls in a row, about 20 s on a Pi 3B,
/// and all of it again on every tap, every skip and every autoplay top-up.
/// Whatever the phone sent meanwhile queued up behind it and landed at once at
/// the end (issue #5). Playing needs the tracks around the cursor, no more.
#[tokio::test]
async fn tapping_a_track_in_a_whole_library_looks_up_only_the_tracks_around_it() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);

    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;

    let fetched = harness.engine().catalog_fetches();
    assert!(
        fetched.len() <= ONE_ROUND_TRIP,
        "one tap looked up {} tracks; timeline:\n{}",
        fetched.len(),
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().track_id, library[1_500]);
    let (queue, cursor) = harness.player_queue();
    assert_eq!(queue, library, "the player must hold the whole library");
    assert_eq!(cursor, Some(library[1_500]));
    // What plays now and what plays next have their details: the title the
    // moOde overlay shows, the length the progress bar draws.
    let tracks = harness.engine().queue_tracks();
    for index in [1_500, 1_501] {
        assert_eq!(
            tracks[index].title,
            format!("track {}", library[index]),
            "queue position {index} has no details"
        );
    }
    harness.assert_player_queue_matches_the_cloud();
    harness.assert_invariants();
}

/// A second tap in the same library looks up nothing the renderer already has.
///
/// The app pushes the whole library again for every tap, and the cloud
/// re-announces it for every autoplay top-up; the tracks in it have not
/// changed. Asking the catalog about them again is what made every gesture
/// cost the same twenty seconds as the first.
#[tokio::test]
async fn a_second_tap_in_the_same_library_looks_up_nothing_twice() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;
    harness.let_the_load_windows_expire();

    harness
        .controller()
        .push_queue_and_play(&library, 1_510)
        .await;

    let fetched = harness.engine().catalog_fetches();
    let mut seen = std::collections::HashSet::new();
    let again: Vec<u64> = fetched
        .iter()
        .copied()
        .filter(|id| !seen.insert(*id))
        .collect();
    assert!(
        again.is_empty(),
        "looked up {} tracks a second time; timeline:\n{}",
        again.len(),
        harness.rendered_timeline()
    );
    assert_eq!(harness.engine().snapshot().track_id, library[1_510]);
    assert_eq!(harness.player_queue().1, Some(library[1_510]));
    harness.assert_invariants();
}

/// Tracks the catalog has withdrawn keep their places in the player's queue.
///
/// They used to be dropped. The player then held 1,992 of the cloud's 2,000
/// tracks, so every position past the first gap named a different track than
/// the cloud's — and the daemon's queue publisher, seeing a queue that was not
/// the cloud's, pushed it BACK as a new queue starting at track 0. In issue
/// #5's log that is `Pushed local queue to Connect (1992 tracks, start=0)`:
/// the phone jumps to the top of the library, and the cloud answers with yet
/// another queue to look up.
///
/// Kept in place, they are marked unplayable, so the player's own advance
/// skips them the way it skips any track it cannot stream.
#[tokio::test]
async fn withdrawn_tracks_keep_their_places_in_the_queue() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    let withdrawn = [library[1_495], library[1_502]];
    harness.engine().withdraw(&withdrawn);

    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;

    harness.assert_player_queue_matches_the_cloud();
    assert_eq!(harness.player_queue().1, Some(library[1_500]));
    let tracks = harness.engine().queue_tracks();
    for index in [1_495, 1_502] {
        assert!(
            !tracks[index].streamable,
            "withdrawn track at {index} must be marked unplayable"
        );
    }
    assert!(tracks[1_501].streamable);
    harness.assert_invariants();
}

/// The rest of the library fills in behind playback, and moves nothing.
///
/// Every position is in the player's queue from the first tap, but only the
/// tracks near the cursor have titles; the rest are looked up in the
/// background. That has to leave the listener alone: no reload, no cursor
/// move, no queue rebuilt under a cursor that has moved on meanwhile. Each
/// track is looked up once, and withdrawn ones end up marked unplayable.
#[tokio::test]
async fn the_rest_of_the_library_fills_in_behind_playback_and_moves_nothing() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    let withdrawn = [library[10], library[1_990]];
    harness.engine().withdraw(&withdrawn);
    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;
    harness.let_the_load_windows_expire();
    // The listener skips ahead before the fill-in gets anywhere.
    harness
        .controller()
        .tap_next_track(library[1_501], Some(library[1_502]))
        .await;
    let calls_before = harness.engine_calls().len();

    harness.let_the_queue_fill_in().await;

    let during: Vec<EngineCall> = harness
        .engine_calls()
        .into_iter()
        .skip(calls_before)
        .collect();
    assert!(
        during.is_empty(),
        "the fill-in must not touch playback or the queue's order; it did {during:?}"
    );
    assert_eq!(harness.engine().snapshot().track_id, library[1_501]);
    assert_eq!(harness.player_queue().1, Some(library[1_501]));
    let tracks = harness.engine().queue_tracks();
    for (index, track) in tracks.iter().enumerate() {
        if withdrawn.contains(&track.id) {
            assert!(
                !track.streamable,
                "withdrawn track at {index} still playable"
            );
        } else {
            assert_eq!(
                track.title,
                format!("track {}", library[index]),
                "queue position {index} never got its details"
            );
        }
    }
    // A withdrawn track is asked about twice by design: `track/getList` leaves
    // it out, and `track/get` is asked why.
    let fetched = harness.engine().catalog_fetches();
    let mut seen = std::collections::HashSet::new();
    let twice = fetched
        .iter()
        .filter(|id| !withdrawn.contains(id) && !seen.insert(**id))
        .count();
    assert_eq!(twice, 0, "{twice} tracks were looked up twice");
    harness.assert_player_queue_matches_the_cloud();
    harness.assert_invariants();
}

/// A newer queue stops the old queue's fill-in where it stands.
///
/// Tapping into a different library while the first one is still filling in
/// must not leave forty calls' worth of lookups running for a queue nobody is
/// playing — on a Pi they compete with the stream for the one network link.
#[tokio::test]
async fn a_newer_queue_stops_the_old_queues_fill_in() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let first = library(LIBRARY_LEN);
    let second: Vec<u64> = library(LIBRARY_LEN).iter().map(|id| id + 100_000).collect();
    harness.controller().push_queue_and_play(&first, 0).await;
    harness.let_the_load_windows_expire();
    harness.controller().push_queue_and_play(&second, 0).await;

    harness.let_the_queue_fill_in().await;

    let fetched = harness.engine().catalog_fetches();
    let of_the_first = fetched.iter().filter(|id| first.contains(id)).count();
    assert!(
        of_the_first <= ONE_ROUND_TRIP,
        "{of_the_first} tracks of the replaced queue were looked up"
    );
    let tracks = harness.engine().queue_tracks();
    assert_eq!(harness.player_queue().0, second);
    assert!(
        tracks
            .iter()
            .all(|track| track.title == format!("track {}", track.id)),
        "the queue that replaced it must still fill in"
    );
    harness.assert_invariants();
}

/// A track the cloud names far from the cursor gets its details when it loads.
///
/// The fill-in works outward from the cursor, so a jump across the library
/// (a tap on a track further down the same list, without a new push) can land
/// on an entry that is still a bare id. The load looks the track up anyway,
/// for its length; that answer fills the entry too, so the overlay is not left
/// without a title until the fill-in gets there.
#[tokio::test]
async fn a_track_named_far_from_the_cursor_gets_its_details_when_it_loads() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    harness.controller().push_queue_and_play(&library, 0).await;
    harness.let_the_load_windows_expire();

    harness
        .controller()
        .tap_next_track(library[1_000], Some(library[1_001]))
        .await;

    assert_eq!(harness.engine().snapshot().track_id, library[1_000]);
    assert_eq!(harness.player_queue().1, Some(library[1_000]));
    assert_eq!(
        harness.engine().queue_tracks()[1_000].title,
        format!("track {}", library[1_000])
    );
    harness.assert_player_queue_matches_the_cloud();
    harness.assert_invariants();
}

/// Whether every entry of the player's queue has the details the catalog
/// gives it, i.e. the fill-in is done. Withdrawn tracks are exempt.
fn every_track_has_its_details(harness: &ControllerHarness, withdrawn: &[u64]) -> bool {
    harness
        .engine()
        .queue_tracks()
        .iter()
        .filter(|track| !withdrawn.contains(&track.id))
        .all(|track| track.title == format!("track {}", track.id) && track.streamable)
}

/// A call that fails during the fill-in is tried again until the library has
/// its details.
///
/// The fill-in used to give up at the first failed call. Every track it had
/// not reached stayed a bare id: the player's own advance then started them
/// with no title for the overlay or the hooks, and without the flag that says
/// the catalog will not stream them.
#[tokio::test(start_paused = true)]
async fn a_wifi_blip_during_the_fill_in_is_retried_until_the_library_fills_in() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    harness.controller().push_queue_and_play(&library, 0).await;
    harness.engine().fail_the_next_track_lists(3);

    harness.let_the_queue_fill_in().await;

    assert!(
        every_track_has_its_details(&harness, &[]),
        "the fill-in gave up with tracks still bare"
    );
    harness.assert_invariants();
}

/// A failed lookup around the cursor still puts the queue in, and the tapped
/// track still plays.
///
/// The push is recorded as applied before the lookup runs. Bailing out on the
/// lookup left the PREVIOUS queue in the player, an identical re-push skipped
/// as a duplicate, and the queue publisher free to push the old queue back
/// over the cloud's. An id is all a load needs.
#[tokio::test]
async fn a_failed_lookup_around_the_cursor_still_installs_the_queue() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    harness.engine().fail_the_next_track_lists(1);

    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;

    harness.assert_player_queue_matches_the_cloud();
    assert_eq!(harness.player_queue().1, Some(library[1_500]));
    assert_eq!(harness.engine().snapshot().track_id, library[1_500]);
    harness.let_the_queue_fill_in().await;
    assert!(every_track_has_its_details(&harness, &[]));
    harness.assert_invariants();
}

/// A network error is not taken for a withdrawn track.
///
/// `track/get` is asked about whatever `track/getList` left out, and a failed
/// call used to be recorded as "withdrawn" for the rest of the session: the
/// track was marked unplayable and the player's own advance skipped it.
#[tokio::test(start_paused = true)]
async fn a_network_error_is_not_taken_for_a_withdrawn_track() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    harness.engine().leave_out_of_lists(&[library[1_505]]);
    harness.engine().fail_the_next_track_gets(1);

    harness
        .controller()
        .push_queue_and_play(&library, 1_500)
        .await;

    assert!(
        harness.engine().queue_tracks()[1_505].streamable,
        "a failed call marked the track unplayable"
    );
    harness.let_the_queue_fill_in().await;
    assert!(every_track_has_its_details(&harness, &[]));
    harness.assert_invariants();
}

/// An identical push leaves the running fill-in alone.
///
/// The cloud re-announces the same queue on reconnects and on unrelated
/// edits. That is not a new queue, so it starts no fill-in of its own, and it
/// must not cancel the one already running either, or the queue stays bare.
#[tokio::test]
async fn an_identical_push_leaves_the_running_fill_in_alone() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let library = library(LIBRARY_LEN);
    let items = harness.controller().push_queue(&library, 0).await;
    harness.controller().tap_track(&items, 0).await;
    harness.let_the_load_windows_expire();

    harness.controller().announce_queue(&items, 0).await;
    harness.let_the_queue_fill_in().await;

    assert!(
        every_track_has_its_details(&harness, &[]),
        "the re-announcement cancelled the fill-in"
    );
    harness.assert_invariants();
}

/// Clearing the queue from the phone leaves the box with nothing to play and
/// nothing to push back (issue #20).
///
/// The cloud empties its queue and stops the renderer. The player used to keep
/// the paused track as a one-track queue, and that is a queue the cloud does
/// not hold: two seconds later the daemon's publisher, which pushes the
/// player's queue whenever it differs from the cloud's, sent it back as a
/// fresh `QUEUE_LOAD_TRACKS`, and the cloud answered by playing it from 0:00.
/// The publisher is daemon-side and out of reach here; the queue it compares
/// is not.
///
/// The stop itself carries no position, and used to be followed by a seek to
/// the cached one on a stopped engine; and its answer named the cleared track
/// and its successor, which the cloud rejected as "not found in queue".
#[tokio::test]
async fn clearing_the_queue_while_paused_leaves_nothing_to_push_back() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(9_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();
    harness.controller().tap_pause().await;

    harness.controller().tap_clear_queue().await;

    assert!(harness.queue_snapshot().await.queue_items.is_empty());
    harness.assert_player_queue_matches_the_cloud();

    let timeline = harness.timeline();
    let step = timeline.last().expect("the clear was recorded");
    assert!(
        step.engine_calls.contains(&EngineCall::Stop),
        "the cloud's stop must stop the player; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        !step
            .engine_calls
            .iter()
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "nothing to seek once stopped; timeline:\n{}",
        harness.rendered_timeline()
    );
    let (_, answer) = step
        .reports
        .iter()
        .rev()
        .find(|(message_type, _)| message_type == "MESSAGE_TYPE_RNDR_SRVR_STATE_UPDATED")
        .expect("the stop is answered");
    assert_eq!(answer["playing_state"], 1);
    // "No item" is stated as the cloud's own -1. Left out, it reads as item 0,
    // which the cleared queue does not hold either: on a Pi the cloud refused
    // every such report, dropped the renderer 18 s later, and never sent the
    // SET_STATE for the next album the phone picked.
    assert_eq!(
        (
            answer["current_queue_item_id"].as_i64(),
            answer["next_queue_item_id"].as_i64()
        ),
        (Some(-1), Some(-1)),
        "the answer must name no item, the way the cloud says it: {answer}"
    );
    assert_eq!(harness.view().transport, Transport::Stopped);

    // The report loop goes on reporting the stopped player. It must say the
    // same.
    harness.report_tick().await;
    let tick = harness.timeline();
    let (_, report) = tick
        .last()
        .and_then(|step| step.reports.last())
        .expect("the tick reported");
    assert_eq!(
        report["current_queue_item_id"].as_i64(),
        Some(-1),
        "the report loop names an item of the cleared queue: {report}"
    );
    harness.assert_invariants();
}

/// The first "next" after the Qobuz app joins a session this renderer is
/// already playing must play the track it names (issue #27).
///
/// The app opens with a SetState whose `playing_state` is 0 — UNKNOWN: it has
/// not seen a state yet. That frame changes nothing in the player, but it went
/// into the cached renderer state, and a skip that states no playing state of
/// its own resolves against that cache. Resolved to UNKNOWN, the skip moved the
/// queue cursor and loaded nothing; the cloud's state-only play that follows
/// then resumed the OLD track, and the app snapped back to it. The second
/// "next" worked, because that play had overwritten the cached 0.
///
/// With the skip loading, the play behind it is the next trap: the skip states
/// no position, so the cached one was still the OUTGOING track's, and once the
/// new track was audible that play seeked it there.
#[tokio::test]
async fn the_first_skip_after_the_app_joins_plays_the_track_it_names() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    let items = harness.controller().push_queue(&TRACKS, 1).await;
    harness.controller().tap_track(&items, 1).await;
    harness.advance_playback(7_900);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    harness
        .controller()
        .joins_without_knowing_the_state(&items[1])
        .await;
    harness.advance_playback(9_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    // The new track opens fast — it was prefetched — so the audio thread
    // has adopted it by the time the cloud's state-only play follows.
    harness.make_the_audio_thread_lag();
    let before = harness.engine_calls().len();
    harness
        .controller()
        .tap_next_without_a_playing_state(&items[2], None)
        .await;
    harness.audio_thread_catches_up();
    harness.controller().tap_play().await;

    let streams: Vec<_> = harness
        .engine_calls()
        .into_iter()
        .skip(before)
        .filter_map(|call| match call {
            EngineCall::StartStream { track_id, .. } => Some(track_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        streams,
        vec![TRACKS[2]],
        "the skip must open exactly one stream, for the track it named; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(
        !harness
            .engine_calls()
            .into_iter()
            .skip(before)
            .any(|call| matches!(call, EngineCall::Seek { .. })),
        "the play behind the skip must not seek the new track to where the old one was; timeline:\n{}",
        harness.rendered_timeline()
    );
    harness.report_tick().await;
    assert_eq!(harness.engine().snapshot().track_id, TRACKS[2]);
    assert!(
        harness.engine().snapshot().position < 2,
        "the new track starts at the top"
    );
    assert_eq!(harness.player_queue().1, Some(TRACKS[2]));
    assert_eq!(
        harness.view().track_id,
        Some(items[2].queue_item_id),
        "the screen must stay on the track skipped to; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert_eq!(harness.view().transport, Transport::Playing);
    harness.assert_invariants();
}

/// Moving playback off this device gives the audio device back at once
/// (issue #28), and only then: a pause, or the stop inside a track change,
/// keep it so the next Play reuses it.
///
/// On moOde the next thing on the DAC is another player. MPD does not retry,
/// and a play inside the seconds a plain stop keeps the device failed with
/// "Device or resource busy", three times out of three.
#[tokio::test]
async fn moving_playback_elsewhere_releases_the_device() {
    let harness = ControllerHarness::new().await;
    harness.become_active_renderer().await;
    harness.controller().push_queue_and_play(&TRACKS, 0).await;
    harness.advance_playback(20_000);
    harness.report_tick().await;
    harness.let_the_load_windows_expire();

    let before = harness.engine_calls().len();
    harness.controller().move_playback_elsewhere().await;

    let after: Vec<_> = harness.engine_calls().into_iter().skip(before).collect();
    assert_eq!(
        after,
        vec![EngineCall::StopAndRelease],
        "standing down must stop AND release, nothing else; timeline:\n{}",
        harness.rendered_timeline()
    );
    assert!(!harness.engine().snapshot().is_playing);
    harness.assert_invariants();
}
