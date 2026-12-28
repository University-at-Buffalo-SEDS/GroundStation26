//! The fill safety step in the station: the 8.9 kg Nitrous lock and its
//! ignore switch, the 1000 kg cell never the fill source, the zero warning,
//! and ABORT untouched by all of it.
use super::*;
use crate::fill_targets::FillSource;
use crate::rocket_commands::ActuatorBoardCommands as A;

async fn station() -> (Arc<AppState>, tokio::sync::mpsc::Receiver<TelemetryCommand>) {
    let mut state = crate::state::tests::test_app_state().await;
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    *state.state.lock().unwrap() = FlightState::Idle;
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    state.set_umbilical_valve_state(A::NitrogenOpen as u8, false);
    (state, rx)
}

const COMMANDS: [TelemetryCommand; 9] = [
    TelemetryCommand::Nitrous,
    TelemetryCommand::NitrousClose,
    TelemetryCommand::Nitrogen,
    TelemetryCommand::NitrogenClose,
    TelemetryCommand::Dump,
    TelemetryCommand::NormallyOpen,
    TelemetryCommand::CancelFill,
    TelemetryCommand::PauseFill,
    TelemetryCommand::Abort,
];

#[tokio::test]
async fn at_the_limit_only_nitrous_opens_are_refused_and_the_switch_lifts_that() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, _rx) = station().await;
    let before: Vec<bool> = COMMANDS
        .iter()
        .map(|c| state.is_command_allowed(c))
        .collect();
    mass_lock::observe(&state, Some(9.0));
    assert!(state.gse.lock().unwrap().mass_lock.locked());
    for (cmd, was) in COMMANDS.iter().zip(&before) {
        let now = state.is_command_allowed(cmd);
        if matches!(cmd, TelemetryCommand::Nitrous) {
            assert!(!now, "Nitrous open is locked");
            assert_eq!(
                command_refusal_reason(&state, cmd).as_deref(),
                Some(mass_lock::LOCKED_REASON)
            );
        } else {
            assert_eq!(now, *was, "{cmd:?} is not affected by the fill mass limit");
        }
    }
    for cmd in [
        TelemetryCommand::StartFill,
        TelemetryCommand::ValveSelfTest,
        TelemetryCommand::StartFillDumpTest,
    ] {
        assert!(!state.is_command_allowed(&cmd), "{cmd:?}");
        assert_eq!(
            command_refusal_reason(&state, &cmd).as_deref(),
            Some(mass_lock::LOCKED_REASON),
            "{cmd:?}"
        );
    }
    // An open Nitrous: its toggle closes, and stays available.
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    assert_eq!(
        mass_lock::refusal_now(&state, &TelemetryCommand::Nitrous),
        None
    );
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    // The switch removes the lock's effect only.
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        assert!(rt.mass_lock.ignore(Some("op".into()), 1, now));
    }
    for (cmd, was) in COMMANDS.iter().zip(&before) {
        assert_eq!(
            state.is_command_allowed(cmd),
            *was,
            "{cmd:?} with the switch on"
        );
    }
    // ABORT and Cancel fill end the switch.
    for (cmd, ends) in [
        (TelemetryCommand::PauseFill, false),
        (TelemetryCommand::CancelFill, true),
        (TelemetryCommand::Abort, true),
    ] {
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            rt.mass_lock.ignore(None, 1, now);
        }
        let _dispatch = dispatch_gate();
        handle_command_inner(&state, &cmd, None, None);
        assert_eq!(
            state.gse.lock().unwrap().mass_lock.ignored().is_none(),
            ends,
            "{cmd:?}"
        );
    }
}

#[tokio::test]
async fn the_policy_shows_the_lock_with_its_reason_and_abort_stays_offered() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _rx) = station().await;
    mass_lock::observe(&state, Some(9.4));
    crate::sequences::refresh_action_policy_now(&state);
    let policy = state.action_policy_snapshot();
    let control = |cmd: &str| policy.controls.iter().find(|c| c.cmd == cmd).cloned();
    let nitrous = control("Nitrous").expect("Nitrous control");
    assert!(!nitrous.enabled);
    assert_eq!(
        nitrous.disabled_reason.as_deref(),
        Some(mass_lock::LOCKED_REASON)
    );
    let start = control("StartFill").expect("StartFill control");
    assert!(!start.enabled);
    assert_eq!(
        start.disabled_reason.as_deref(),
        Some(mass_lock::LOCKED_REASON)
    );
    assert!(start.confirm.is_none(), "a refused start asks no question");
    let abort = control("Abort").expect("Abort control");
    assert!(
        abort.enabled,
        "ABORT is never locked by the fill mass limit"
    );
    // The status names the state, the reason and the switch.
    let status = mass_lock::status(&state.gse.lock().unwrap());
    assert_eq!(status["locked"], true);
    assert_eq!(status["refuses_open"], true);
    assert_eq!(status["reason"], mass_lock::LOCKED_REASON);
    assert_eq!(status["switch"]["label"], mass_lock::SWITCH_LABEL);
    assert!(
        status["switch"]["confirm"]["message"]
            .as_str()
            .unwrap()
            .contains("reads 9.40 kg")
    );
}

#[tokio::test]
async fn a_nitrous_open_at_the_limit_is_closed_once_and_never_after_launch() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, mut rx) = station().await;
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    mass_lock::observe(&state, Some(8.95));
    let input = state.gse.lock().unwrap().input(true, true);
    assert!(!mass_lock::tick(&state, input), "no fill to pause");
    assert!(matches!(
        rx.try_recv(),
        Ok(TelemetryCommand::AutomaticNitrousClose { .. })
    ));
    // Not again while it is on its way, however often the tick runs.
    for _ in 0..20 {
        mass_lock::tick(&state, input);
    }
    assert!(rx.try_recv().is_err(), "no needless repeat");
    // With the switch on, nothing is closed.
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    mass_lock::tick(&state, input);
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.mass_lock.ignore(None, 1, now);
    }
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    mass_lock::tick(&state, input);
    assert!(rx.try_recv().is_err(), "the switch is on");
}

#[tokio::test]
async fn after_launch_the_limit_sends_nothing() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, mut rx) = station().await;
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    mass_lock::observe(&state, Some(9.0));
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(&state, input);
    assert!(rx.try_recv().is_err(), "no automatic close after Launch");
}

#[tokio::test]
async fn the_1000_kg_cell_never_starts_a_fill_and_is_not_chosen_with_a_loaded_tank() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, _rx) = station().await;
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = FillSource::Kg1000Absolute;
    state.set_fill_targets(targets.clone());
    assert!(!state.is_command_allowed(&TelemetryCommand::StartFill));
    assert_eq!(
        command_refusal_reason(&state, &TelemetryCommand::StartFill).as_deref(),
        Some(fill_source::START_REFUSAL)
    );
    crate::sequences::refresh_action_policy_now(&state);
    let policy = state.action_policy_snapshot();
    let start = policy
        .controls
        .iter()
        .find(|c| c.cmd == "StartFill")
        .unwrap();
    assert!(!start.enabled);
    assert_eq!(
        start.disabled_reason.as_deref(),
        Some(fill_source::START_REFUSAL)
    );
    // Switching to it: refused while the tank may hold nitrous.
    targets.fill_source = FillSource::Kg50;
    state.set_fill_targets(targets.clone());
    let refusal = |state: &AppState| {
        let rt = state.gse.lock().unwrap();
        fill_source::switch_refusal(state, &rt, FillSource::Kg50, FillSource::Kg1000Absolute)
    };
    // No tank pressure known: may hold nitrous.
    assert_eq!(refusal(&state), Some(fill_source::SWITCH_REFUSAL));
    state.gse.lock().unwrap().observe_pressure(Some(2.0));
    assert_eq!(refusal(&state), None, "an empty tank");
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    assert_eq!(
        refusal(&state),
        Some(fill_source::SWITCH_REFUSAL),
        "Nitrous open"
    );
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    state.gse.lock().unwrap().observe_pressure(Some(600.0));
    assert_eq!(
        refusal(&state),
        Some(fill_source::SWITCH_REFUSAL),
        "pressure"
    );
    // Back to the 50 kg cell is always free.
    let rt = state.gse.lock().unwrap();
    assert_eq!(
        fill_source::switch_refusal(&state, &rt, FillSource::Kg1000Absolute, FillSource::Kg50),
        None
    );
    drop(rt);
    let choices = fill_source::choices(&state, FillSource::Kg50);
    assert_eq!(choices[1]["value"], "kg1000_absolute");
    assert_eq!(choices[1]["disabled"], true);
    assert_eq!(choices[1]["reason"], fill_source::SWITCH_REFUSAL);
    assert_eq!(choices[0]["disabled"], false);
}

#[tokio::test]
async fn the_limit_reads_the_50_kg_cell_whatever_the_fill_source() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _rx) = station().await;
    let mut targets = state.fill_targets_snapshot();
    targets.fill_source = FillSource::Kg1000Absolute;
    state.set_fill_targets(targets);
    // The selected fill mass reads about zero, the 50 kg cell 9 kg.
    state.gse.lock().unwrap().observe_mass(Some(0.1));
    mass_lock::observe(&state, Some(9.0));
    assert!(!state.is_command_allowed(&TelemetryCommand::Nitrous));
    assert_eq!(
        command_refusal_reason(&state, &TelemetryCommand::Nitrous).as_deref(),
        Some(mass_lock::LOCKED_REASON)
    );
}

#[tokio::test]
async fn start_fill_asks_about_the_zero_and_always_continues_with_the_answer() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, _rx) = station().await;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    let feed = |kg: f32| {
        for _ in 0..5 {
            mass_lock::observe(&state, Some(kg));
        }
    };
    feed(0.05);
    assert_eq!(
        fill_zero::start_refusal(&state, &TelemetryCommand::StartFill, None),
        None,
        "a zero within 0.2 kg asks nothing"
    );
    feed(-0.6);
    for _ in 0..40 {
        mass_lock::observe(&state, Some(-0.6));
    }
    let refusal = fill_zero::start_refusal(&state, &TelemetryCommand::StartFill, None)
        .expect("the plain press is refused with the question");
    assert!(refusal.contains("Zero not confirmed"), "{refusal}");
    assert_eq!(
        fill_zero::start_refusal(
            &state,
            &TelemetryCommand::StartFill,
            Some(fill_zero::CONFIRM_ID)
        ),
        None,
        "Continue always continues"
    );
    // Other commands are never asked.
    for cmd in COMMANDS {
        assert_eq!(fill_zero::start_refusal(&state, &cmd, None), None);
    }
    // The question rides on the Start fill control while it applies.
    let question = {
        let rt = state.gse.lock().unwrap();
        fill_zero::warning(&state, &rt, false).expect("question")
    };
    assert_eq!(question.id, fill_zero::CONFIRM_ID);
    // The station's own automatic zero before a fill asks nothing: it zeroes.
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(true);
    assert_eq!(
        fill_zero::start_refusal(&state, &TelemetryCommand::StartFill, None),
        None
    );
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    // No live reading: no question (the fresh-mass refusal's case).
    mass_lock::observe(&state, None);
    assert_eq!(
        fill_zero::start_refusal(&state, &TelemetryCommand::StartFill, None),
        None
    );
}
