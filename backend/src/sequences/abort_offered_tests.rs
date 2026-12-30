//! ABORT is always offered (Rylan, 2026-12-29): in every served action policy
//! the Abort control is enabled, with no disabled_reason, attempt_message or
//! confirm, and the station admits an authorized operator's manual Abort.
//! Iterated over the states that disable other controls: every phase, fill
//! sequence step and key/software switch, every station mode, the launch
//! lock, the fill safety locks, launch-sequence-only, an active Valve Board
//! sequence, board aborts, the latched station Abort, missing boards, the
//! HITL interlocks and a live HTFP stream. The RRLS mirror is in
//! primary_mirror/tests.rs (it needs an RRLS process).
use super::*;
use crate::station_mode::Mode;
use crate::types::{Board, TelemetryCommand};
use axum::http::StatusCode;

const MODES: [Mode; 5] = [
    Mode::Normal,
    Mode::TestFire,
    Mode::Testing,
    Mode::IntegratedGroundTest,
    Mode::Hitl,
];

const PHASES: [FlightState; 17] = [
    FlightState::Startup,
    FlightState::Idle,
    FlightState::PreFill,
    FlightState::FillTest,
    FlightState::NitrogenFill,
    FlightState::NitrousFill,
    FlightState::Armed,
    FlightState::Launch,
    FlightState::Ascent,
    FlightState::Coast,
    FlightState::Apogee,
    FlightState::Descent,
    FlightState::Reefing,
    FlightState::Landed,
    FlightState::Recovery,
    FlightState::Aborted,
    FlightState::InFlight,
];

const STEPS: [SequenceStep; 19] = [
    SequenceStep::SetupValves,
    SequenceStep::NitrogenFill,
    SequenceStep::CloseNitrogen,
    SequenceStep::NitrogenLeakCheck,
    SequenceStep::DumpNitrogen,
    SequenceStep::CloseDump,
    SequenceStep::AwaitFillTestDecision,
    SequenceStep::RecoverNitrogenClose,
    SequenceStep::RecoverNitrogenVent,
    SequenceStep::RecoverNitrogenCloseDump,
    SequenceStep::OpenNitrous,
    SequenceStep::NitrousSoak,
    SequenceStep::CloseNitrous,
    SequenceStep::RecoverNitrousClose,
    SequenceStep::RecoverNitrousVent,
    SequenceStep::RecoverNitrousCloseDump,
    SequenceStep::CloseNormallyOpen,
    SequenceStep::RetractFillLines,
    SequenceStep::ArmedReady,
];

/// The one Abort control of `policy` is offered, as served.
#[track_caller]
pub(crate) fn assert_abort_offered(policy: &ActionPolicyMsg, case: &str) {
    let abort: Vec<_> = policy
        .controls
        .iter()
        .filter(|c| c.cmd == "Abort")
        .collect();
    assert_eq!(abort.len(), 1, "{case}: exactly one Abort control");
    let abort = abort[0];
    assert!(abort.enabled, "{case}: Abort enabled");
    assert_eq!(abort.disabled_reason, None, "{case}");
    assert_eq!(abort.attempt_message, None, "{case}");
    assert_eq!(abort.confirm, None, "{case}");
    let json = serde_json::to_value(abort).unwrap();
    for key in ["disabled_reason", "attempt_message", "confirm"] {
        assert!(json.get(key).is_none(), "{case}: {key} served: {json}");
    }
}

#[track_caller]
fn served(state: &AppState, case: &str) {
    assert_abort_offered(&state.action_policy_snapshot(), case);
}

/// An operator allowed to send Abort (and nothing else).
fn operator() -> crate::auth::AuthPrincipal {
    let mut principal = crate::proximity_lock::test_support::principal(false, "operator");
    principal.command_access.allowed_commands = vec!["Abort".into()];
    principal
}

/// The station admits the operator's manual Abort. Last in a case: the
/// press itself ends the launch lock and latches the station Abort.
async fn admitted(state: &Arc<AppState>, case: &str) {
    let (status, message) = crate::web::dispatch_authorized_command(
        state.clone(),
        operator(),
        TelemetryCommand::Abort,
        0,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{case}: {message}");
}

fn see_every_board(state: &AppState) {
    let now = crate::telemetry_task::get_current_timestamp_ms();
    for board in Board::ALL {
        state.mark_board_seen(board.sender_id(), now);
    }
}

#[test]
fn offer_abort_clears_every_disabling_field_and_adds_a_missing_control() {
    let mut policy = default_action_policy();
    for control in policy.controls.iter_mut().filter(|c| c.cmd == "Abort") {
        control.enabled = false;
        control.disabled_reason = Some("blocked".into());
        control.attempt_message = Some("refused".into());
        control.confirm = Some(crate::gse::overpressure::supply_open_confirmation());
    }
    offer_abort(&mut policy);
    assert_abort_offered(&policy, "cleared");
    policy.controls.retain(|c| c.cmd != "Abort");
    offer_abort(&mut policy);
    assert_abort_offered(&policy, "added");
    // Nothing else changes.
    let mut other = default_action_policy();
    let before = other.clone();
    offer_abort(&mut other);
    assert_eq!(other, before);
}

/// Every phase, fill step and key/software switch, in every mode, with the
/// boards missing and then all seen.
#[tokio::test]
async fn every_phase_step_and_switch_in_every_mode_offers_abort() {
    for mode in MODES {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        let cfg = SequenceConfig::from_env();
        for boards_seen in [false, true] {
            if boards_seen {
                see_every_board(&state);
            }
            for phase in PHASES {
                *state.state.lock().unwrap() = phase;
                let steps: &[SequenceStep] = if is_fill_state(phase) {
                    &STEPS
                } else {
                    &STEPS[..1]
                };
                for &step in steps {
                    let runtime = SequenceRuntime::from_policy_state(SequencePolicyState {
                        step,
                        ..SequencePolicyState::default()
                    });
                    for (key_enabled, software_buttons_enabled) in
                        [(true, true), (true, false), (false, true), (false, false)]
                    {
                        let mut policy = build_policy(
                            &state,
                            &cfg,
                            &runtime,
                            PolicyInputs {
                                flight_state: phase,
                                key_enabled,
                                software_buttons_enabled,
                                valves: ValveSnapshot {
                                    retract: Some(true),
                                    ..ValveSnapshot::default()
                                },
                                now_ms: crate::telemetry_task::get_current_timestamp_ms(),
                            },
                        );
                        policy.key_enabled = key_enabled;
                        policy.software_buttons_enabled = software_buttons_enabled;
                        state.set_action_policy(policy);
                        served(
                            &state,
                            &format!(
                                "{mode:?} {phase:?} {step:?} key={key_enabled} \
                                 software={software_buttons_enabled} boards={boards_seen}"
                            ),
                        );
                    }
                }
            }
        }
        admitted(&state, &format!("{mode:?}")).await;
        served(&state, &format!("{mode:?} after the press"));
    }
}

/// The launch lock (valves and sequences by hand refused) in every phase,
/// with and without the latched station Abort.
#[tokio::test]
async fn the_launch_lock_in_every_phase_offers_abort() {
    for mode in [Mode::Normal, Mode::TestFire, Mode::Hitl] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        for phase in PHASES {
            let state = crate::state::tests::test_app_state().await;
            see_every_board(&state);
            *state.state.lock().unwrap() = phase;
            refresh_action_policy_now(&state);
            crate::launch_lock::sent(&state);
            if phase != FlightState::Aborted {
                assert!(crate::launch_lock::active(&state), "{mode:?} {phase:?}");
                let policy = state.action_policy_snapshot();
                assert!(
                    policy
                        .controls
                        .iter()
                        .any(|c| c.cmd == "Dump" && !c.enabled),
                    "{mode:?} {phase:?}: the lock is served"
                );
            }
            let case = format!("{mode:?} {phase:?} launch lock");
            served(&state, &case);
            state.set_abort_indicator_latched(true);
            served(&state, &format!("{case}, station Abort latched"));
            admitted(&state, &case).await;
        }
    }
}

/// The fill mass limit, launch-sequence-only and an active Valve Board
/// sequence (fill-system manual control refused), alone and together.
#[tokio::test]
async fn the_fill_safety_locks_offer_abort() {
    for mode in [Mode::Normal, Mode::TestFire, Mode::Testing, Mode::Hitl] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        see_every_board(&state);
        for phase in [
            FlightState::Idle,
            FlightState::NitrousFill,
            FlightState::Armed,
        ] {
            *state.state.lock().unwrap() = phase;
            crate::gse::mass_lock::trip_for_test(&state, 9.4);
            refresh_action_policy_now(&state);
            served(&state, &format!("{mode:?} {phase:?} fill mass limit"));
            crate::sequence_access::set(&state, true, Some("administrator".into())).unwrap();
            refresh_action_policy_now(&state);
            served(&state, &format!("{mode:?} {phase:?} launch sequence only"));
            state
                .operator_queue
                .current_fill_launch_report_for_test(true);
            refresh_action_policy_now(&state);
            assert!(state.operator_queue.fill_launch_active());
            served(&state, &format!("{mode:?} {phase:?} VB sequence active"));
        }
        admitted(&state, &format!("{mode:?} fill safety")).await;
        crate::sequence_access::set(&state, false, Some("administrator".into())).unwrap();
    }
}

/// Each board reporting Abort, then all of them, then the station's own
/// latched Abort, and boards gone silent.
#[tokio::test]
async fn board_aborts_and_missing_boards_offer_abort() {
    for mode in [Mode::Normal, Mode::TestFire, Mode::Hitl] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        // No board ever seen.
        refresh_action_policy_now(&state);
        served(&state, &format!("{mode:?} no boards"));
        see_every_board(&state);
        *state.state.lock().unwrap() = FlightState::Armed;
        for (n, &board) in Board::ALL.iter().enumerate() {
            let now = std::time::Instant::now();
            state.board_abort.observe_abort(board, now, 100 + n as u64);
            if let Some(status) = state.board_status.lock().unwrap().get_mut(&board) {
                status.last_seen_instant = Some(now);
            }
            refresh_action_policy_now(&state);
            served(&state, &format!("{mode:?} {board:?} reports Abort"));
        }
        state.set_abort_indicator_latched(true);
        *state.state.lock().unwrap() = FlightState::Aborted;
        refresh_action_policy_now(&state);
        served(&state, &format!("{mode:?} station Abort latched"));
        admitted(&state, &format!("{mode:?} board aborts")).await;
    }
}

/// HITL with the button and launch interlocks unsatisfied.
#[tokio::test]
async fn hitl_interlocks_offer_abort() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    for phase in PHASES {
        *state.state.lock().unwrap() = phase;
        refresh_action_policy_now(&state);
        if !state.hitl_button_interlock_satisfied() {
            let policy = state.action_policy_snapshot();
            assert!(
                policy
                    .controls
                    .iter()
                    .any(|c| c.cmd == "Dump" && !c.enabled),
                "{phase:?}: the button interlock is served"
            );
        }
        served(&state, &format!("HITL {phase:?} interlocks"));
    }
    admitted(&state, "HITL interlocks").await;
}

/// A live HTFP stream (over-range tank pressure) changes nothing for Abort.
#[tokio::test]
async fn a_live_htfp_stream_offers_abort() {
    use crate::htfp_live::tests as htfp;
    let _guard = htfp::TEST_LOCK.lock().await;
    crate::htfp_live::reset_for_test();
    for mode in [Mode::TestFire, Mode::Normal] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let root = crate::recording_export::tests::TestDirectory::new();
        let (state, _rx) = htfp::station(&root, 1_024).await;
        let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
        let mut batch = htfp::batch(
            &format!("abort-{mode:?}"),
            (0..50).map(|i| htfp::sample(now - 50 + i)).collect(),
        );
        for sample in &mut batch.samples {
            sample.tank_psi = Some(1_400.0);
            sample.kg50 = Some(9.4);
        }
        let (status, _, _) = htfp::post(
            &state,
            Some("htfp-token"),
            serde_json::to_string(&batch).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode:?}");
        for phase in [
            FlightState::Idle,
            FlightState::NitrousFill,
            FlightState::Armed,
        ] {
            *state.state.lock().unwrap() = phase;
            refresh_action_policy_now(&state);
            served(&state, &format!("{mode:?} {phase:?} HTFP streaming"));
        }
        admitted(&state, &format!("{mode:?} HTFP")).await;
        crate::htfp_live::reset_for_test();
    }
}
