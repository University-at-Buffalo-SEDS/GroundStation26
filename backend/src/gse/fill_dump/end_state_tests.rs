//! How a run ends: the QD state is reset once the test leaves its hold (a
//! later Launch needs its own retract and settle, as before), Failed and
//! Cancelled open Dump and Vent once, nothing else does, and a Start is
//! refused before any valve moves.
use super::guard_tests::{abort, in_state, install_router, manual_dump, named};
use super::*;
use gse_sequence::qd_wait::{QdStatus, QdWait};

/// A QD left Ready, as the hold's disconnect could have left it.
fn qd_ready(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    let sent = now.saturating_sub(10_000);
    rt.operational.qd.dispatched(sent);
    assert!(rt.operational.qd.confirm(sent + 1));
    assert_ne!(rt.operational.qd.status(now), QdStatus::NotStarted);
}
/// Exactly the station's boot QD state: Launch needs a fresh retract, its
/// acknowledgement and the full 5 s settle.
fn assert_qd_needs_a_fresh_retract(state: &AppState, label: &str) {
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    assert_eq!(
        rt.operational.qd.status(now),
        QdStatus::NotStarted,
        "{label}"
    );
    assert!(!rt.operational.qd.queued(), "{label}");
    assert!(rt.operational.qd_launch_admission.is_none(), "{label}");
    assert!(rt.operational.qd_dispatch_stamp.is_none(), "{label}");
    let qd = &mut rt.operational.qd;
    assert_eq!(
        qd.queue_launch(now),
        Err("Retract QD before requesting launch"),
        "{label}"
    );
    qd.dispatched(now);
    qd.queue_launch(now).unwrap();
    assert!(qd.confirm(now + 100));
    assert!(
        !qd.take_ready_launch(now + 100 + QdWait::SETTLE_MS - 1),
        "{label}"
    );
    assert!(
        qd.take_ready_launch(now + 100 + QdWait::SETTLE_MS),
        "{label}"
    );
}
fn end(state: &Arc<AppState>) {
    assert!(handle_under_dispatch(
        state,
        &TelemetryCommand::EndFillDumpTest
    ));
}
/// Vent (1) and Dump (2) as last commanded by the station.
fn relief(state: &AppState) -> (Option<bool>, Option<bool>) {
    (pending(state, 1), pending(state, 2))
}
fn forget_relief(state: &AppState) {
    state.set_pending_umbilical_valve_state(1, false);
    state.set_pending_umbilical_valve_state(2, false);
}
fn relief_opened(state: &AppState) -> bool {
    let rt = state.gse.lock().unwrap();
    rt.fill_dump.run.as_ref().unwrap().relief_opened
}
/// Dumps to Empty with a live, noisy reading.
fn to_empty(state: &Arc<AppState>) {
    let mut i = 0;
    while test_state(state) == Some(State::Dumping) && i < 400 {
        let mass = if i % 2 == 0 { 0.02 } else { 0.03 };
        let psi = if i % 2 == 0 { 1.0 } else { 1.1 };
        advance(state, 100, true, mass, psi);
        observe(state);
        i += 1;
    }
    assert_eq!(test_state(state), Some(State::Empty));
}

#[tokio::test]
async fn leaving_the_hold_resets_the_qd_state_for_a_later_launch() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let exits: [(&str, fn(&Arc<AppState>), State); 3] = [
        ("Open Dump or a manual dump", manual_dump, State::Dumping),
        ("ABORT", abort, State::AbortedRecording),
        ("End test", end, State::Cancelled),
    ];
    for (label, exit, reached) in exits {
        let state = in_state(State::HoldFull).await;
        qd_ready(&state);
        // Still at the hold: nothing changes it.
        observe(&state);
        let now = state.gse.lock().unwrap().now();
        assert_eq!(
            state.gse.lock().unwrap().operational.qd.status(now),
            QdStatus::Ready
        );
        exit(&state);
        assert_eq!(test_state(&state), Some(reached), "{label}");
        assert_qd_needs_a_fresh_retract(&state, label);
        state.set_abort_indicator_latched(false);
    }
    // Every end state resets it, the hold reached or not.
    for (label, from) in [
        ("Failed", State::Closing),
        ("Cancelled", State::Closing),
        ("Ended", State::Dumping),
    ] {
        let state = in_state(from).await;
        qd_ready(&state);
        match label {
            "Failed" => advance(&state, 10_001, true, 0.0, 0.0),
            _ => end(&state),
        }
        observe(&state);
        assert!(test_state(&state).is_some_and(State::terminal), "{label}");
        assert_qd_needs_a_fresh_retract(&state, label);
    }
    // A station restart leaves no run and the boot QD state.
    let state = crate::gse::operational_policy::tests::fixture().await;
    assert_qd_needs_a_fresh_retract(&state, "restart");
}

#[tokio::test]
async fn the_holds_disconnect_never_touches_the_launch_qd_state() {
    crate::mode_suite!(Testing);
    let state = in_state(State::HoldFull).await;
    install_router(&state);
    // Consumed by the test (sent or refused with a reason), never the
    // launch path's QD wait.
    assert!(handle_command(
        &state,
        &TelemetryCommand::RetractPlumbing,
        None
    ));
    assert_qd_needs_a_fresh_retract(&state, "after the disconnect");
    // Outside the hold the test leaves RetractPlumbing to the launch path.
    manual_dump(&state);
    assert!(!handle_command(
        &state,
        &TelemetryCommand::RetractPlumbing,
        None
    ));
}

#[tokio::test]
async fn failed_and_cancelled_open_dump_and_vent_once() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    // Failed: Dump and Vent never reported closed.
    let state = in_state(State::Closing).await;
    install_router(&state);
    advance(&state, 10_001, true, 0.0, 0.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::Failed));
    assert_eq!(relief(&state), (Some(true), Some(true)));
    assert!(relief_opened(&state));
    let record = records::record(state.gse.lock().unwrap().fill_dump.run.as_ref().unwrap());
    assert_eq!(record["relief_opened"], true);
    assert!(
        record["reason"]
            .as_str()
            .unwrap()
            .ends_with("The station opened Dump and Vent once.")
    );
    // Once: later ticks send nothing more.
    forget_relief(&state);
    for _ in 0..3 {
        advance(&state, 1_000, true, 0.0, 0.0);
        observe(&state);
    }
    assert_eq!(relief(&state), (Some(false), Some(false)));
    // Cancelled: End before any dump, from the hold and from Closing.
    for from in [State::HoldFull, State::Closing] {
        let state = in_state(from).await;
        install_router(&state);
        assert_eq!(relief(&state), (None, None), "{from:?}");
        end(&state);
        assert_eq!(test_state(&state), Some(State::Cancelled));
        assert_eq!(relief(&state), (Some(true), Some(true)), "{from:?}");
        forget_relief(&state);
        observe(&state);
        end(&state);
        assert_eq!(relief(&state), (Some(false), Some(false)), "{from:?}");
    }
}

#[tokio::test]
async fn completed_aborted_and_interrupted_runs_send_nothing_at_the_end() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    // Empty: Dump and Vent are already open; nothing extra.
    let state = in_state(State::Dumping).await;
    install_router(&state);
    to_empty(&state);
    assert_eq!(relief(&state), (None, None));
    assert!(!relief_opened(&state));
    // Ended while dumping or after an ABORT: nothing.
    for from in [State::Dumping, State::AbortedRecording] {
        let state = in_state(from).await;
        install_router(&state);
        state.set_abort_indicator_latched(false);
        end(&state);
        assert_eq!(test_state(&state), Some(State::Ended), "{from:?}");
        assert_eq!(relief(&state), (None, None), "{from:?}");
    }
    // ABORT wins: a failure while ABORT is latched sends nothing.
    let state = in_state(State::StartingFill).await;
    install_router(&state);
    state.set_abort_indicator_latched(true);
    refuse_fill(&state, "synthetic refusal");
    assert_eq!(test_state(&state), Some(State::Failed));
    assert_eq!(relief(&state), (None, None));
    state.set_abort_indicator_latched(false);
    // Interrupted (the station restarted): the record says so with a prompt
    // to open Dump and Vent by hand; nothing is sent by itself.
    let dir = std::env::temp_dir().join(format!("fill-dump-int-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let value = serde_json::json!({"version":1,"id":"fill_dump_9","started_utc_ms":9,"terminal":false,"state":"holding_full"});
    std::fs::write(dir.join("fill_dump_9.json"), value.to_string()).unwrap();
    records::mark_interrupted(&dir, None);
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("fill_dump_9.json")).unwrap()).unwrap();
    assert_eq!(saved["state"], "interrupted");
    assert_eq!(saved["prompt"], records::INTERRUPTED_PROMPT);
    assert_eq!(saved["reason"], records::INTERRUPTED_PROMPT);
    assert!(records::INTERRUPTED_PROMPT.contains("open Dump and Vent by hand"));
    std::fs::remove_dir_all(&dir).unwrap();
    let state = crate::gse::operational_policy::tests::fixture().await;
    install_router(&state);
    observe(&state);
    assert_eq!(relief(&state), (None, None));
}

#[tokio::test]
async fn a_late_fill_after_a_failed_start_is_refused() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let state = in_state(State::StartingFill).await;
    advance(&state, 60_001, false, 0.0, 0.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::Failed));
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(
            sequence_refusal(&rt.fill_dump, "StartFill"),
            Some(LATE_FILL_REFUSAL)
        );
    }
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::StartFill),
        Some(false)
    );
    // Refused under DISPATCH too (the zero continuation's last step).
    assert!(handle_under_dispatch(&state, &TelemetryCommand::StartFill));
    advance(&state, LATE_FILL_GUARD_MS, false, 0.0, 0.0);
    observe(&state);
    let rt = state.gse.lock().unwrap();
    assert_eq!(sequence_refusal(&rt.fill_dump, "StartFill"), None);
    drop(rt);
    // A run that failed before its fill was begun sets no guard.
    let state = in_state(State::Closing).await;
    advance(&state, 10_001, true, 0.0, 0.0);
    observe(&state);
    assert_eq!(test_state(&state), Some(State::Failed));
    assert!(
        state
            .gse
            .lock()
            .unwrap()
            .fill_dump
            .late_fill_guard_until
            .is_none()
    );
}

/// A station that would admit the Start (its fill can start).
async fn startable() -> Arc<AppState> {
    let state = crate::gse::operational_policy::tests::fixture().await;
    install_router(&state);
    if !crate::runtime_mode::is_hitl() {
        let mut rt = state.gse.lock().unwrap();
        for m in [Milestone::SelfTest, Milestone::NitrogenTest] {
            rt.operational.saved.qualification.complete(m, 0).unwrap();
        }
        rt.engine.status.phase = Phase::Passed;
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
    }
    advance(&state, 10, true, 0.0, 0.0);
    state
}
fn start_request(token: Option<&str>) -> TelemetryCommand {
    bind_request(
        TelemetryCommand::StartFillDumpTest,
        token.map(str::to_owned),
        &named("dana"),
    )
}

#[tokio::test]
async fn a_start_without_a_token_is_refused_before_any_valve_moves() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    assert_eq!(
        token_refusal(&TelemetryCommand::StartFillDumpTest, None),
        Some(TOKEN_REFUSAL)
    );
    assert_eq!(
        token_refusal(&TelemetryCommand::StartFillDumpTest, Some("")),
        Some(TOKEN_REFUSAL)
    );
    assert_eq!(
        token_refusal(&TelemetryCommand::StartFillDumpTest, Some("t")),
        None
    );
    assert_eq!(
        token_refusal(&TelemetryCommand::OpenDumpForTest, None),
        None
    );
    let state = startable().await;
    assert!(handle_under_dispatch(&state, &start_request(None)));
    assert_eq!(test_state(&state), None);
    assert_eq!(relief(&state), (None, None), "nothing was sent");
    // With its token the same Start closes Dump and Vent.
    assert!(handle_under_dispatch(
        &state,
        &start_request(Some("token-d"))
    ));
    assert_eq!(test_state(&state), Some(State::Closing));
    assert_eq!(relief(&state), (Some(false), Some(false)));
}

#[tokio::test]
async fn an_armed_or_launching_station_refuses_the_start() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let refusal = |state: &AppState| {
        let launch = launch_block(state);
        start_refusal(&state.gse.lock().unwrap(), true, false, launch)
    };
    let state = startable().await;
    assert_eq!(refusal(&state), None);
    for armed in [
        crate::types::FlightState::Armed,
        crate::types::FlightState::Launch,
        crate::types::FlightState::Ascent,
    ] {
        state.set_local_flight_state(armed);
        let reason = refusal(&state).unwrap();
        assert!(
            reason.ends_with(": the fill and dump test is refused"),
            "{armed:?} {reason}"
        );
        assert_eq!(
            command_allowed(&state, &TelemetryCommand::StartFillDumpTest),
            Some(false)
        );
        assert!(handle_under_dispatch(&state, &start_request(Some("t"))));
        assert_eq!(test_state(&state), None);
        assert_eq!(relief(&state), (None, None));
    }
    if !crate::runtime_mode::is_hitl() {
        let state = startable().await;
        assert_eq!(refusal(&state), None);
        // An armed station (the fill target reached) keeps Launch allowed.
        {
            let mut rt = state.gse.lock().unwrap();
            rt.operational.saved.qualification.begin_fill(0).unwrap();
            rt.operational
                .saved
                .qualification
                .complete(Milestone::FillTarget, 0)
                .unwrap();
        }
        let reason = refusal(&state).unwrap();
        assert!(reason.contains("The station is armed"), "{reason}");
    }
}

#[test]
fn the_record_is_the_same_when_built_outside_the_lock() {
    let mut run = Run {
        controller: Controller::start(0, 5.0, EmptyRule::default()).unwrap(),
        id: run_id(1_765_800_000_000),
        started_utc_ms: 1_765_800_000_000,
        operator: None,
        dump_operator: None,
        mode: "testing".into(),
        authority: None,
        fill_spawned: false,
        held_full: false,
        relief_opened: true,
        recorded_state: None,
        warnings: Vec::new(),
    };
    run.warnings.push("w".into());
    let record = records::record(&run);
    assert_eq!(records::snapshot(&run).into_record(), record);
    assert_eq!(record["relief_opened"], true);
    assert!(record["series"].is_array());
}

/// Rylan (2026-12-28): from the Launch press until the launch ends the
/// sequences that move valves do not start either, with a clear reason, and
/// start again afterwards; Cancel, Pause and ABORT stay open meanwhile.
#[tokio::test]
async fn the_valve_moving_sequences_are_locked_during_launch_but_cancel_pause_and_abort_are_not() {
    let state = startable().await;
    let sequences = [
        TelemetryCommand::StartFill,
        TelemetryCommand::ContinueFillSequence,
        TelemetryCommand::NitrogenTest,
        TelemetryCommand::ValveSelfTest,
        TelemetryCommand::Turbocharge,
        TelemetryCommand::StartFillDumpTest,
        TelemetryCommand::OpenDumpForTest,
    ];
    let open = [
        TelemetryCommand::CancelFill,
        TelemetryCommand::PauseFill,
        TelemetryCommand::Abort,
        TelemetryCommand::EndFillDumpTest,
    ];
    let allowed = |state: &AppState, cmds: &[TelemetryCommand]| {
        cmds.iter()
            .map(|cmd| state.is_command_allowed(cmd))
            .collect::<Vec<_>>()
    };
    let before = allowed(&state, &sequences);
    let open_before = allowed(&state, &open);
    println!(
        "launch-lock sequences {:?}: {before:?} open {open_before:?}",
        crate::runtime_mode::current()
    );
    if !crate::runtime_mode::is_hitl() {
        assert!(
            before[0],
            "StartFill starts on this station before the Launch"
        );
    }
    assert!(open_before[2], "ABORT is always open");
    // A Launch press admitted at the door, then in the worker's hands, sent.
    let hold = state.launch_mode_gate.admit().unwrap();
    crate::launch_lock::begin(&state);
    let held = crate::launch_lock::press(&state);
    crate::launch_lock::sent(&state);
    drop((held, hold));
    let policy = state.action_policy_snapshot();
    for cmd in &sequences {
        let name = crate::sequences::command_name(cmd);
        assert_eq!(
            crate::launch_lock::command_refusal(&state, cmd),
            Some(crate::launch_lock::SEQUENCE_REASON),
            "{name}"
        );
        assert!(!state.is_command_allowed(cmd), "{name} must be refused");
        if let Some(control) = policy.controls.iter().find(|c| c.cmd == name) {
            assert!(!control.enabled, "{name}");
            assert_eq!(
                control.disabled_reason.as_deref(),
                Some(crate::launch_lock::SEQUENCE_REASON),
                "{name}"
            );
        }
    }
    for cmd in &open {
        assert_eq!(
            crate::launch_lock::command_refusal(&state, cmd),
            None,
            "{cmd:?}"
        );
    }
    assert_eq!(
        allowed(&state, &open),
        open_before,
        "Cancel, Pause and ABORT stay open"
    );
    // The Valve Board reports its sequence's end: they start again.
    crate::launch_lock::report(&state, true);
    crate::launch_lock::report(&state, false);
    assert!(!crate::launch_lock::active(&state));
    assert_eq!(allowed(&state, &sequences), before);
}
