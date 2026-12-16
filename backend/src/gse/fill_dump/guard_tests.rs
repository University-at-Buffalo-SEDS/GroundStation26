//! While a fill and dump test runs, every GSE sequence it does not own is
//! refused (with its reason), nothing records Armed, ABORT still works, and
//! each Start or Open Dump and Vent carries its own request's operator.
use super::*;

const ACTIVE: [State; 6] = [
    State::Closing,
    State::StartingFill,
    State::Filling,
    State::HoldFull,
    State::Dumping,
    State::AbortedRecording,
];
/// Refused in every active state.
const OTHER_SEQUENCES: [TelemetryCommand; 4] = [
    TelemetryCommand::ValveSelfTest,
    TelemetryCommand::NitrogenTest,
    TelemetryCommand::Turbocharge,
    TelemetryCommand::ContinueFillSequence,
];
/// Never refused by the test.
const KEPT: [TelemetryCommand; 12] = [
    TelemetryCommand::PauseFill,
    TelemetryCommand::CancelFill,
    TelemetryCommand::EndFillDumpTest,
    TelemetryCommand::OpenDumpForTest,
    TelemetryCommand::Abort,
    TelemetryCommand::Dump,
    TelemetryCommand::NormallyOpen,
    TelemetryCommand::Nitrogen,
    TelemetryCommand::NitrogenClose,
    TelemetryCommand::Nitrous,
    TelemetryCommand::NitrousClose,
    TelemetryCommand::RetractPlumbing,
];

/// A station with a running test in `target`, reached through its real
/// transitions.
pub(super) async fn in_state(target: State) -> Arc<AppState> {
    let state = crate::gse::operational_policy::tests::fixture().await;
    state.gse.lock().unwrap().test_now_ms = Some(1_000);
    begin(&state);
    let steps: &[fn(&Arc<AppState>)] = match target {
        State::Closing => &[],
        State::StartingFill => &[closed],
        State::Filling => &[closed, filling],
        State::HoldFull => &[to_hold],
        State::Dumping => &[to_hold, manual_dump],
        State::AbortedRecording => &[to_hold, abort],
        _ => unreachable!(),
    };
    for step in steps {
        step(&state);
    }
    assert_eq!(test_state(&state), Some(target));
    state
}
fn closed(state: &Arc<AppState>) {
    advance(state, 200, false, 0.0, 0.0);
    observe(state);
}
fn filling(state: &Arc<AppState>) {
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    advance(state, 200, false, 0.0, 0.0);
    observe(state);
}
pub(super) fn manual_dump(state: &Arc<AppState>) {
    advance(state, 200, true, 5.0, 700.0);
    observe(state);
}
pub(super) fn abort(state: &Arc<AppState>) {
    state.set_abort_indicator_latched(true);
    observe(state);
}
fn start_fill_refused(state: State) -> bool {
    matches!(
        state,
        State::Closing | State::Dumping | State::AbortedRecording
    )
}

#[tokio::test]
async fn other_sequences_are_refused_in_every_active_state() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    for target in ACTIVE {
        let state = in_state(target).await;
        let mut refused = OTHER_SEQUENCES.to_vec();
        if start_fill_refused(target) {
            refused.push(TelemetryCommand::StartFill);
        }
        for cmd in &refused {
            let name = crate::sequences::command_name(cmd);
            assert_eq!(
                crate::gse::command_allowed(&state, cmd),
                Some(false),
                "{target:?} {name}"
            );
            assert!(!state.is_command_allowed(cmd), "{target:?} {name}");
            assert_eq!(
                command_refusal_reason(&state, cmd).as_deref(),
                Some(RUNNING_REFUSAL),
                "{target:?} {name}"
            );
            // Checked again under DISPATCH: consumed, nothing sent.
            assert!(handle_under_dispatch(&state, cmd), "{target:?} {name}");
            assert_eq!(test_state(&state), Some(target), "{name}");
        }
        // Auto Cold Flow has its own route and status.
        let cold_flow = crate::gse::cold_flow::status(&state);
        assert!(!cold_flow.start_available, "{target:?}");
        assert_eq!(cold_flow.reason, RUNNING_REFUSAL, "{target:?}");
        // The operator sees each one disabled with the reason.
        let mut policy = state.action_policy_snapshot();
        crate::gse::decorate_policy(&state, &mut policy);
        for name in ["ValveSelfTest", "NitrogenTest", "Turbocharge"] {
            let control = policy.controls.iter().find(|c| c.cmd == name).unwrap();
            assert!(!control.enabled, "{target:?} {name}");
            assert_eq!(
                control.disabled_reason.as_deref(),
                Some(RUNNING_REFUSAL),
                "{target:?} {name}"
            );
        }
        let start_fill = policy
            .controls
            .iter()
            .find(|c| c.cmd == "StartFill")
            .unwrap();
        if start_fill_refused(target) || target == State::StartingFill {
            assert!(!start_fill.enabled, "{target:?}");
            assert_eq!(
                start_fill.disabled_reason.as_deref(),
                Some(RUNNING_REFUSAL),
                "{target:?}"
            );
        }
        for pending_key in [0, 1, 2, 3, 4, 9, 10] {
            if !matches!(target, State::Closing | State::StartingFill) {
                assert_eq!(
                    pending(&state, pending_key),
                    None,
                    "{target:?} {pending_key}"
                );
            }
        }
        state.set_abort_indicator_latched(false);
    }
}

#[tokio::test]
async fn the_tests_own_controls_and_abort_stay_available() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    for target in ACTIVE {
        let state = in_state(target).await;
        let session_refusal = |cmd: &TelemetryCommand| {
            sequence_refusal(
                &state.gse.lock().unwrap().fill_dump,
                crate::sequences::command_name(cmd),
            )
        };
        for cmd in &KEPT {
            assert_eq!(session_refusal(cmd), None, "{target:?} {cmd:?}");
        }
        // The test's own fill: its start, Pause/Resume and a top-off.
        assert_eq!(
            session_refusal(&TelemetryCommand::StartFill).is_some(),
            start_fill_refused(target),
            "{target:?}"
        );
        // ABORT: never refused by the test, handled by the normal path, and
        // the test moves to recording.
        assert_eq!(
            fill_dump::command_allowed(&state, &TelemetryCommand::Abort),
            None
        );
        assert_ne!(
            crate::gse::command_allowed(&state, &TelemetryCommand::Abort),
            Some(false),
            "{target:?}"
        );
        assert!(!handle_under_dispatch(&state, &TelemetryCommand::Abort));
        abort(&state);
        assert_eq!(test_state(&state), Some(State::AbortedRecording));
        state.set_abort_indicator_latched(false);
    }
}

#[tokio::test]
async fn nothing_records_armed_in_any_active_state() {
    crate::mode_suite!(Testing, TestFire);
    for target in ACTIVE {
        let state = in_state(target).await;
        let target_kg = state.fill_targets_snapshot().nitrous.target_mass_kg;
        let mut rt = state.gse.lock().unwrap();
        for m in [Milestone::SelfTest, Milestone::NitrogenTest] {
            let _ = rt.operational.saved.qualification.complete(m, 0);
        }
        let _ = rt.operational.saved.qualification.begin_fill(0);
        rt.operational.running = true;
        rt.operational.target_reached = Some(target_kg);
        rt.engine.status.phase = Phase::Paused;
        rt.observe_mass(Some(target_kg));
        let input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::PauseSetup, input);
        assert_ne!(
            rt.operational.saved.qualification.stage(),
            gse_sequence::qualification::MissionStage::Armed,
            "{target:?}"
        );
        assert!(!rt.operational.saved.qualification.launch_qualified());
        drop(rt);
        state.set_abort_indicator_latched(false);
    }
}

pub(super) fn named(username: &str) -> crate::auth::AuthPrincipal {
    let mut principal = principal();
    principal.username = Some(username.into());
    principal
}

#[tokio::test]
async fn each_start_carries_its_own_requests_operator() {
    crate::mode_suite!(Testing, TestFire, Hitl);
    let state = crate::gse::operational_policy::tests::fixture().await;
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
    let start = |token: &str, user: &str| {
        bind_request(
            TelemetryCommand::StartFillDumpTest,
            Some(token.into()),
            &named(user),
        )
    };
    // A refused Start (ABORT latched) leaves nothing behind.
    state.set_abort_indicator_latched(true);
    assert!(handle_under_dispatch(&state, &start("token-a", "alice")));
    assert_eq!(test_state(&state), None);
    state.set_abort_indicator_latched(false);
    // A Start without a bound request finds no staged operator.
    assert!(handle_under_dispatch(
        &state,
        &TelemetryCommand::StartFillDumpTest
    ));
    assert_eq!(test_state(&state), None);
    // Two operators: the admitted request's own identity is used.
    let bob = start("token-b", "bob");
    assert_eq!(crate::sequences::command_name(&bob), START);
    assert!(
        !format!("{bob:?}").contains("token-b"),
        "token never logged"
    );
    assert!(handle_under_dispatch(&state, &bob));
    assert_eq!(test_state(&state), Some(State::Closing));
    {
        let rt = state.gse.lock().unwrap();
        let run = rt.fill_dump.run.as_ref().unwrap();
        assert_eq!(run.operator.as_deref(), Some("bob"));
        let authority = run.authority.as_ref().unwrap();
        assert_eq!(authority.token.as_deref(), Some("token-b"));
        assert_eq!(authority.principal.username.as_deref(), Some("bob"));
    }
    // A second Start (alice) is refused and does not replace bob.
    assert!(handle_under_dispatch(&state, &start("token-a", "alice")));
    let rt = state.gse.lock().unwrap();
    assert_eq!(
        rt.fill_dump.run.as_ref().unwrap().operator.as_deref(),
        Some("bob")
    );
}

#[tokio::test]
async fn open_dump_records_its_own_requests_operator_and_needs_one() {
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = hitl_state().await;
    install_router(&state);
    to_hold(&state);
    // Unbound: refused, nothing sent.
    assert!(handle_under_dispatch(
        &state,
        &TelemetryCommand::OpenDumpForTest
    ));
    assert_eq!(test_state(&state), Some(State::HoldFull));
    assert_eq!(pending(&state, 2), None);
    let open = bind_request(TelemetryCommand::OpenDumpForTest, None, &named("carol"));
    assert_eq!(crate::sequences::command_name(&open), OPEN_DUMP);
    assert_eq!(
        command_allowed(&state, &open),
        command_allowed(&state, &TelemetryCommand::OpenDumpForTest)
    );
    assert!(handle_under_dispatch(&state, &open));
    let rt = state.gse.lock().unwrap();
    let run = rt.fill_dump.run.as_ref().unwrap();
    assert_eq!(
        run.controller.state(),
        State::Dumping,
        "{:?}",
        rt.engine.status.message
    );
    assert_eq!(run.dump_operator.as_deref(), Some("carol"));
    assert_eq!(records::record(run)["dump_operator"], "carol");
}

#[test]
fn start_and_open_dump_need_the_fill_controls_permissions() {
    assert_eq!(
        required_permission(&TelemetryCommand::StartFillDumpTest),
        Some("StartFill")
    );
    assert_eq!(
        required_permission(&TelemetryCommand::OpenDumpForTest),
        Some("CancelFill")
    );
    assert_eq!(
        required_permission(&TelemetryCommand::EndFillDumpTest),
        None
    );
    assert_eq!(required_permission(&TelemetryCommand::Abort), None);
}

#[test]
fn the_testing_command_list_is_the_normal_list_plus_the_test() {
    use crate::station_mode::Mode;
    let normal = crate::types::client_command_names(Mode::Normal);
    let testing = crate::types::client_command_names(Mode::Testing);
    assert_eq!(&testing[..normal.len()], normal);
    assert_eq!(&testing[normal.len()..], COMMANDS);
}

/// A command router with a Valve Board side that accepts every packet, so
/// valve commands are queued (and their pending states set).
pub(super) fn install_router(state: &AppState) {
    // A command router with a Valve Board side that accepts every packet.
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let valve_side = router.add_side_packed_with_options(
        "umbilical_comms",
        |_| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let discovery = sedsnet::discovery::build_discovery_announce(
        crate::types::Board::ValveBoard.sender_id(),
        123,
        &[crate::telemetry_schema::endpoint("VALVE_BOARD")],
    )
    .unwrap();
    router
        .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&discovery), valve_side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let _ = state.topology_router.set(router);
}
