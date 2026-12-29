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
    mass_lock::trip_for_test(&state, 9.0);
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
    mass_lock::trip_for_test(&state, 9.4);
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

/// A station with a real SEDSnet link to the boards (idle when everything
/// sent was delivered) and the command queue the telemetry task reads.
async fn routed_station() -> (
    Arc<AppState>,
    tokio::sync::mpsc::Receiver<TelemetryCommand>,
    Arc<sedsnet::router::Router>,
    super::tests::TestCommands,
) {
    let (mut state, sent, peer) = super::tests::button_test_state().await;
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    Arc::get_mut(&mut state).unwrap().cmd_tx = tx;
    (state, rx, peer, sent)
}

/// One station tick at `now` with the 50 kg cell at the limit and Nitrous
/// reading `open` (None: no report, the board is away). Each automatic close
/// goes to SEDSnet as the telemetry task sends it, and the link delivers it.
/// Returns the automatic closes of this tick.
fn tick_at(
    state: &Arc<AppState>,
    rx: &mut tokio::sync::mpsc::Receiver<TelemetryCommand>,
    peer: &sedsnet::router::Router,
    now: u64,
    open: Option<bool>,
) -> usize {
    {
        let mut rt = state.gse.lock().unwrap();
        rt.test_now_ms = Some(now);
        if let Some(open) = open {
            rt.observe_valve(A::NitrousOpen as u8, open);
        }
        for _ in 0..mass_lock::TRIP_COUNT {
            rt.mass_lock
                .observe(now, Some(9.0 + (now % 7) as f32 * 0.001));
        }
    }
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(state, input);
    let mut closes = 0;
    while let Ok(cmd) = rx.try_recv() {
        if matches!(cmd, TelemetryCommand::AutomaticNitrousClose { .. }) {
            crate::telemetry_task::queue_automatic_controller_command(
                state.topology_router.get().unwrap(),
                crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                CLOSE[4],
            )
            .unwrap();
            closes += 1;
        }
    }
    super::tests::pump_test_link(state, peer);
    closes
}

/// Review M2: a delivered close is the end (a stuck valve or limit switch
/// gets no stream of closes); one more only after the board was away; never
/// a third.
#[tokio::test]
async fn a_delivered_close_is_not_repeated_and_one_more_follows_only_a_board_away() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, mut rx, peer, sent) = routed_station().await;
    let delivered = || {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(kind, bytes)| kind == "ACTUATOR_COMMAND" && bytes[0] & 0x7f == CLOSE[4])
            .count()
    };
    let mut now = 10_000;
    let mut closes = tick_at(&state, &mut rx, &peer, now, Some(true));
    assert_eq!(closes, 1, "the first close");
    assert_eq!(delivered(), 1);
    // Delivered, SEDSnet idle, Nitrous still reads open: 60 s of ticks.
    for _ in 0..300 {
        now += 200;
        closes += tick_at(&state, &mut rx, &peer, now, Some(true));
    }
    assert_eq!(closes, 1, "no repeat of a delivered close");
    // The board away (no report for 6 s), then back with Nitrous open.
    for _ in 0..30 {
        now += 200;
        closes += tick_at(&state, &mut rx, &peer, now, None);
    }
    assert_eq!(closes, 1, "nothing is sent to a board that is away");
    now += 200;
    closes += tick_at(&state, &mut rx, &peer, now, Some(true));
    assert_eq!(closes, 2, "one more close once it is back");
    // Never a third, whatever happens next.
    for round in 0..3 {
        for _ in 0..30 {
            now += 200;
            closes += tick_at(&state, &mut rx, &peer, now, None);
        }
        for _ in 0..50 {
            now += 200;
            closes += tick_at(&state, &mut rx, &peer, now, Some(true));
        }
        assert_eq!(closes, 2, "round {round}");
    }
    assert_eq!(delivered(), 2);
}

/// Review M3: an operator close (or Cancel) on its way, or anything SEDSnet
/// still holds, is a close in progress: the lock's first close waits.
#[tokio::test]
async fn the_first_close_waits_for_a_close_on_its_way() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, mut rx, peer, _sent) = routed_station().await;
    state.set_pending_umbilical_valve_state(A::NitrousOpen as u8, false);
    let mut now = 10_000;
    for _ in 0..10 {
        now += 200;
        assert_eq!(tick_at(&state, &mut rx, &peer, now, Some(true)), 0);
    }
    // SEDSnet holds an actuator command (not yet delivered): still waits.
    state
        .pending_umbilical_valve_states
        .lock()
        .unwrap()
        .remove(&(A::NitrousOpen as u8));
    let router = state.topology_router.get().unwrap().clone();
    crate::telemetry_task::queue_automatic_controller_command(
        &router,
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        CLOSE[4],
    )
    .unwrap();
    {
        let mut rt = state.gse.lock().unwrap();
        now += 200;
        rt.test_now_ms = Some(now);
        rt.observe_valve(A::NitrousOpen as u8, true);
        rt.mass_lock.observe(now, Some(9.01));
    }
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(&state, input);
    assert!(rx.try_recv().is_err(), "SEDSnet still holds a close");
    // Delivered and Nitrous still open: the lock's own close goes now.
    super::tests::pump_test_link(&state, &peer);
    now += 200;
    assert_eq!(tick_at(&state, &mut rx, &peer, now, Some(true)), 1);
}

#[tokio::test]
async fn a_nitrous_open_at_the_limit_is_closed_once_and_never_while_ignored() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, mut rx, peer, _sent) = routed_station().await;
    let mut now = 10_000;
    assert_eq!(tick_at(&state, &mut rx, &peer, now, Some(true)), 1);
    for _ in 0..20 {
        now += 200;
        assert_eq!(
            tick_at(&state, &mut rx, &peer, now, Some(true)),
            0,
            "no needless repeat"
        );
    }
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        assert!(rt.mass_lock.ignore(None, 1, now));
    }
    now += 200;
    assert_eq!(
        tick_at(&state, &mut rx, &peer, now, Some(true)),
        0,
        "the switch is on"
    );
}

#[tokio::test]
async fn after_launch_the_limit_sends_nothing() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, mut rx, peer, _sent) = routed_station().await;
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    assert_eq!(
        tick_at(&state, &mut rx, &peer, 10_000, Some(true)),
        0,
        "no automatic close after Launch"
    );
}

#[tokio::test]
async fn the_1000_kg_cell_never_starts_a_fill_and_is_not_chosen_with_a_loaded_tank() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, _rx) = station().await;
    // The fill mass limit watched (its own refusal is another test's).
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .assume_watched_for_test();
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
    mass_lock::trip_for_test(&state, 9.0);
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

/// The ignore switch is for the fill it was switched on in: any stop of that
/// fill (a pause, a fault, the end) ends it.
#[tokio::test]
async fn a_fill_that_stops_ends_the_ignore_switch() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    for stop in [Phase::PauseSetup, Phase::Paused, Phase::Fault, Phase::Idle] {
        let (state, _rx) = station().await;
        mass_lock::trip_for_test(&state, 9.0);
        state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
        let input = state.gse.lock().unwrap().input(true, true);
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            assert!(rt.mass_lock.ignore(None, 1, now));
        }
        mass_lock::tick(&state, input);
        assert!(
            state.gse.lock().unwrap().mass_lock.ignored().is_some(),
            "on while the fill runs"
        );
        state.gse.lock().unwrap().engine.status.phase = stop;
        mass_lock::tick(&state, input);
        assert!(
            state.gse.lock().unwrap().mass_lock.ignored().is_none(),
            "{stop:?} ends it"
        );
        // Switched on again at the stop (the tank is locked), it stays until
        // the next fill stops.
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now();
            assert!(rt.mass_lock.ignore(None, 2, now));
        }
        mass_lock::tick(&state, input);
        assert!(state.gse.lock().unwrap().mass_lock.ignored().is_some());
    }
}

/// Rylan, msg559 Q1: the automatic zero before a fill never zeroes away
/// nitrous left in the tank: not with the tank PT above 30 psi, and not after
/// a fill since the last checkout even when the PT reads about 0 (a floating
/// or failed PT). The operator is told why.
#[tokio::test]
async fn the_automatic_zero_never_zeroes_away_nitrous_left_in_the_tank() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let refused = |state: &Arc<AppState>| {
        state
            .notifications_snapshot()
            .iter()
            .filter(|n| {
                n.message
                    .contains("Automatic zero before the fill not taken")
            })
            .map(|n| n.message.clone())
            .collect::<Vec<_>>()
    };
    // The tank PT above the threshold.
    let (state, _rx) = station().await;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(true);
    state.gse.lock().unwrap().observe_pressure(Some(250.0));
    assert!(
        !crate::auto_zero::before_fill(&state, &TelemetryCommand::StartFill),
        "no automatic zero"
    );
    let said = refused(&state);
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("250 psi, above 30 psi"), "{}", said[0]);
    // A fill since the last checkout, the PT reading about 0.
    let (state, _rx) = station().await;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(true);
    state.gse.lock().unwrap().observe_pressure(Some(0.5));
    state.set_umbilical_valve_state(A::NitrousOpen as u8, true);
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(&state, input);
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    mass_lock::tick(&state, input);
    assert!(state.gse.lock().unwrap().mass_lock.filled());
    state.gse.lock().unwrap().observe_pressure(Some(0.5));
    assert!(!crate::auto_zero::before_fill(
        &state,
        &TelemetryCommand::StartFill
    ));
    let said = refused(&state);
    assert_eq!(said.len(), 1);
    assert!(
        said[0].contains("since the tank was last shown empty"),
        "{}",
        said[0]
    );
    // Once the tank is shown empty again (the vent rule and the nitrogen
    // test have their own tests), an empty tank is zeroed as before.
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .set_filled_for_test(false);
    state.gse.lock().unwrap().observe_pressure(Some(0.5));
    assert_eq!(fill_zero::automatic_zero_refusal(&state), None);
    // Switched off, nothing is said.
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    state.gse.lock().unwrap().observe_pressure(Some(250.0));
    assert!(!crate::auto_zero::before_fill(
        &state,
        &TelemetryCommand::StartFill
    ));
    assert_eq!(refused(&state).len(), 1);
}

/// Rylan, msg559 Q2: the release (below 8.7 kg for 3 s) only allows an
/// operator to unlock Nitrous; nothing re-opens or unlocks by itself.
#[tokio::test]
async fn after_the_release_only_an_operator_unlocks_nitrous() {
    crate::mode_suite!(Normal, TestFire, Testing, Hitl);
    let (state, mut rx) = station().await;
    mass_lock::trip_for_test(&state, 9.0);
    let feed = |from: u64, to: u64, kg: f32| {
        let mut t = from;
        while t <= to {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(t);
            rt.mass_lock.observe(t, Some(kg + (t % 7) as f32 * 0.001));
            t += 50;
        }
    };
    feed(10_000, 15_000, 8.0);
    assert!(state.gse.lock().unwrap().mass_lock.release_ready());
    // A minute later: still locked; every Nitrous open still refused.
    feed(15_050, 75_000, 8.0);
    let served = {
        let rt = state.gse.lock().unwrap();
        mass_lock::status(&rt)
    };
    assert_eq!(served["release_ready"], true);
    assert_eq!(served["reopen"]["available"], true);
    assert_eq!(served["reason"], mass_lock::READY_REASON);
    // Back on the station clock with fresh valve reports (the interlocks).
    state.gse.lock().unwrap().test_now_ms = None;
    state.set_umbilical_valve_state(A::NitrousOpen as u8, false);
    state.set_umbilical_valve_state(A::NitrogenOpen as u8, false);
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(&state, input);
    assert!(!state.is_command_allowed(&TelemetryCommand::Nitrous));
    assert!(rx.try_recv().is_err(), "nothing is sent");
    let locked_reason = command_refusal_reason(&state, &TelemetryCommand::Nitrous);
    // The operator's reopen, while the cell is still watched.
    assert!(state.gse.lock().unwrap().mass_lock.reopen(75_000));
    assert!(!state.gse.lock().unwrap().mass_lock.locked());
    // The limit no longer refuses Nitrous (other station checks may still).
    let reason = command_refusal_reason(&state, &TelemetryCommand::Nitrous);
    assert_ne!(reason, locked_reason, "the lock's refusal is gone");
    assert_ne!(reason.as_deref(), Some(mass_lock::LOCKED_REASON));
    assert!(rx.try_recv().is_err(), "allowing Nitrous opens nothing");
}

/// Review H1: Start fill (every way it arrives) is refused, and shown
/// disabled, while the limit cannot be watched and the ignore switch is off;
/// a valve self-test or a Nitrous open is not.
#[tokio::test]
async fn a_fill_does_not_start_while_the_limit_cannot_be_watched() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _rx) = station().await;
    let starts = [
        TelemetryCommand::StartFill,
        TelemetryCommand::StartFillDumpTest,
        TelemetryCommand::QueuedOperator {
            recovery_origin: None,
            generation: 0,
            launch_revision: None,
            command: Box::new(TelemetryCommand::StartFill),
            plumbing_origin: None,
            launch_hold: None,
        },
    ];
    for cmd in &starts {
        assert_eq!(
            mass_lock::refusal_now(&state, cmd),
            Some(mass_lock::START_NOT_WATCHED),
            "{cmd:?}: no reading"
        );
    }
    assert_eq!(
        mass_lock::refusal_now(&state, &TelemetryCommand::ValveSelfTest),
        None
    );
    assert_eq!(
        mass_lock::refusal_now(&state, &TelemetryCommand::Nitrous),
        None
    );
    crate::sequences::refresh_action_policy_projection(&state);
    let mut policy = state.action_policy_snapshot();
    // This station refuses Start fill for another reason too, which it keeps
    // (the limit's reason comes after every other refusal) ...
    let other = policy
        .controls
        .iter()
        .find(|c| c.cmd == "StartFill")
        .expect("Start fill control")
        .disabled_reason
        .clone();
    assert!(other.is_some_and(|r| r != mass_lock::START_NOT_WATCHED));
    // ... and a Start fill nothing else refuses is shown disabled with the
    // limit's reason.
    for control in &mut policy.controls {
        if control.cmd == "StartFill" {
            control.enabled = true;
            control.disabled_reason = None;
        }
    }
    mass_lock::decorate_policy(&state, &state.gse.lock().unwrap(), &mut policy);
    let start = policy
        .controls
        .iter()
        .find(|c| c.cmd == "StartFill")
        .expect("Start fill control");
    assert!(!start.enabled);
    assert_eq!(
        start.disabled_reason.as_deref(),
        Some(mass_lock::START_NOT_WATCHED)
    );
    // The switch may go on now, and then a fill may start.
    let served = mass_lock::status(&state.gse.lock().unwrap());
    assert_eq!(served["switch"]["available"], true);
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.mass_lock.ignore(Some("op".into()), 1, now);
    }
    assert_eq!(mass_lock::refusal_now(&state, &starts[0]), None);
    state.gse.lock().unwrap().mass_lock.end_ignore();
    // Watched: no refusal; frozen: the frozen reason.
    mass_lock::watch_for_test(&state, 4.0);
    assert_eq!(mass_lock::refusal_now(&state, &starts[0]), None);
    {
        let mut rt = state.gse.lock().unwrap();
        let start = rt.now();
        for i in 0..80u64 {
            rt.mass_lock.observe(start + 50 + i * 50, Some(4.25));
        }
        rt.test_now_ms = Some(start + 4_000);
    }
    assert_eq!(
        mass_lock::refusal_now(&state, &starts[0]),
        Some(mass_lock::START_FROZEN)
    );
}

/// Review M3: `filled` (any fill or Nitrous open) clears only when the tank
/// is shown empty: a completed vent, a nitrogen test passed on a low
/// baseline, or the operator's reset. Entering (or resuming) a self-test or
/// nitrogen test does not clear it.
#[tokio::test]
async fn the_filled_flag_is_set_by_nitrous_and_not_cleared_by_a_setup_phase() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let (state, _rx) = station().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.observe_pressure(Some(300.0));
        rt.observe_valve(A::NitrousOpen as u8, true);
    }
    tick_lock(&state);
    assert!(filled(&state));
    state
        .gse
        .lock()
        .unwrap()
        .observe_valve(A::NitrousOpen as u8, false);
    // A self-test or nitrogen test starting or resuming does not clear it.
    for phase in [Phase::SelfSetup, Phase::NitrogenSetup] {
        state.gse.lock().unwrap().engine.status.phase = phase;
        tick_lock(&state);
        assert!(filled(&state), "{phase:?}");
    }
}

fn tick_lock(state: &Arc<AppState>) {
    let input = state.gse.lock().unwrap().input(true, true);
    mass_lock::tick(state, input);
}
fn filled(state: &Arc<AppState>) -> bool {
    state.gse.lock().unwrap().mass_lock.filled()
}
/// The tank PT reads `psi(t)` every `step` ms on the test clock from `from`
/// to `to`, Vent reported open or closed, the 50 kg cell reading `cell` (a
/// live, moving reading; None: no reading), the limit ticking at each sample.
fn feed(
    state: &Arc<AppState>,
    from: u64,
    to: u64,
    step: u64,
    psi: impl Fn(u64) -> f32,
    vent: bool,
    cell: Option<f32>,
) {
    let mut t = from;
    while t <= to {
        {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(t);
            rt.observe_pressure(Some(psi(t)));
            rt.observe_valve(
                crate::rocket_commands::ValveBoardCommands::NormallyOpenOpen as u8,
                vent,
            );
            rt.observe_valve(A::NitrousOpen as u8, false);
            if let Some(kg) = cell {
                rt.mass_lock
                    .observe(t, Some(kg + (t / 100 % 7) as f32 * 0.001));
            }
        }
        tick_lock(state);
        t += step;
    }
}
/// As [`feed`] at a fixed pressure, the cell near empty.
fn feed_tank(state: &Arc<AppState>, from: u64, to: u64, step: u64, psi: f32, vent: bool) {
    feed(state, from, to, step, |_| psi, vent, Some(0.1));
}
/// A real vent from 650 psi: 650 until 12 s, then down to 31 psi by 72 s
/// (Vent open, the cell reading `cell`).
fn decay(state: &Arc<AppState>, cell: Option<f32>) {
    feed(state, 10_100, 12_000, 100, |_| 650.0, false, cell);
    feed(
        state,
        12_100,
        72_000,
        100,
        |t| 650.0 - (t - 12_000) as f32 * (619.0 / 60_000.0),
        true,
        cell,
    );
}
/// `filled` set by a Nitrous open on the test clock at 10 s, the tank PT
/// reading `psi`.
async fn filled_station(psi: f32) -> Arc<AppState> {
    let (state, _rx) = station().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.test_now_ms = Some(10_000);
        rt.observe_pressure(Some(psi));
        rt.observe_valve(A::NitrousOpen as u8, true);
    }
    tick_lock(&state);
    assert!(filled(&state));
    state
}

/// Coordinator review: a vent shows the tank empty only after the tank PT
/// read high and decayed, then stayed low for 60 s with Vent open and no
/// sample gap, the 50 kg cell watched and near empty the same minute.
#[tokio::test]
async fn a_vent_clears_filled_after_a_real_decay_and_a_minute_low_with_the_cell_empty() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = filled_station(650.0).await;
    decay(&state, Some(0.1));
    // Low for 59 s with Vent open: not yet.
    feed_tank(&state, 72_100, 131_100, 100, 5.0, true);
    assert!(filled(&state), "59 s low");
    // 60 s: the tank is shown empty.
    feed_tank(&state, 131_200, 132_200, 100, 5.0, true);
    assert!(!filled(&state), "a completed vent clears it");
}

#[tokio::test]
async fn a_real_decay_with_the_cell_loaded_or_unwatched_never_clears_filled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    for cell in [Some(5.0), Some(0.6), Some(-2.0), Some(-0.6), None] {
        let state = filled_station(650.0).await;
        decay(&state, cell);
        feed(&state, 72_100, 250_000, 100, |_| 5.0, true, cell);
        assert!(filled(&state), "cell {cell:?}");
    }
    // The cell goes silent for a while in the minute: it starts again.
    let state = filled_station(650.0).await;
    decay(&state, Some(0.1));
    feed(&state, 72_100, 110_000, 100, |_| 5.0, true, Some(0.1));
    feed(&state, 110_100, 113_000, 100, |_| 5.0, true, None);
    feed(&state, 113_100, 172_000, 100, |_| 5.0, true, Some(0.1));
    assert!(filled(&state), "59 s since the cell came back");
    feed(&state, 172_100, 173_200, 100, |_| 5.0, true, Some(0.1));
    assert!(!filled(&state));
}

#[tokio::test]
async fn a_pt_dropping_from_high_to_zero_at_once_never_clears_filled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    // 750 psi, then the connector drops: about 0 at once, Vent open, the
    // cell near empty (a cell that reads wrong): never a vent.
    let state = filled_station(750.0).await;
    feed_tank(&state, 10_100, 20_000, 100, 750.0, true);
    feed_tank(&state, 20_100, 300_000, 100, 0.3, true);
    assert!(filled(&state));
    // Within 5 s of a high reading is too fast as well.
    let state = filled_station(750.0).await;
    feed(
        &state,
        10_100,
        14_000,
        100,
        |t| 750.0 - (t - 10_100) as f32 * 0.2,
        true,
        Some(0.1),
    );
    feed_tank(&state, 14_100, 300_000, 100, 0.3, true);
    assert!(filled(&state), "high to low within 5 s");
}

#[tokio::test]
async fn a_pt_floating_at_zero_never_clears_filled_through_a_vent() {
    crate::mode_suite!(Normal, TestFire, Testing);
    // Unplugged, the tank PT floats near 0 psi: it never read high.
    let state = filled_station(0.4).await;
    feed_tank(&state, 10_100, 200_000, 100, 0.4, true);
    assert!(filled(&state));
}

#[tokio::test]
async fn a_brief_vent_or_a_gap_does_not_clear_filled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = filled_station(650.0).await;
    decay(&state, Some(0.1));
    // Vent closed while the tank reads low for minutes.
    feed_tank(&state, 72_100, 150_000, 100, 5.0, false);
    assert!(filled(&state), "Vent closed");
    // Vent open again: the minute starts again from here.
    feed_tank(&state, 150_100, 200_000, 100, 5.0, true);
    assert!(filled(&state), "50 s since Vent opened again");
    // A sample gap over 1 s restarts the minute as well.
    feed_tank(&state, 201_200, 250_000, 100, 5.0, true);
    assert!(filled(&state), "the gap restarted it");
    // One reading above 30 psi restarts it too.
    feed_tank(&state, 250_100, 250_100, 100, 31.0, true);
    feed_tank(&state, 250_200, 300_000, 100, 5.0, true);
    assert!(filled(&state), "a high sample restarted it");
    feed_tank(&state, 300_100, 311_000, 100, 5.0, true);
    assert!(!filled(&state), "a full minute low with Vent open");
}

/// Coordinator review (HIGH): only a nitrogen test the engine passed itself
/// clears `filled`; a restored pass (Cancel fill, a mode switch, cold flow)
/// does not.
#[tokio::test]
async fn only_a_real_nitrogen_test_pass_clears_filled() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let low = gse_sequence::Baseline {
        average_psi: 3.0,
        min_psi: 3.0,
        max_psi: 3.0,
        noise_psi: 1.0,
        samples: 10,
    };
    let state = filled_station(0.0).await;
    state
        .gse
        .lock()
        .unwrap()
        .observe_valve(A::NitrousOpen as u8, false);
    // A restored pass on a low baseline (what Cancel fill and a mode switch
    // do: false, then true again) changes nothing.
    state.gse.lock().unwrap().engine.status.nitrogen_passed = false;
    tick_lock(&state);
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(low.clone());
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.phase = Phase::Passed;
    }
    tick_lock(&state);
    assert!(filled(&state), "a restored pass");
    // The engine's own pass on a high baseline does not clear it ...
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 100.0,
            ..low.clone()
        });
        rt.engine.count_nitrogen_pass_for_test();
    }
    tick_lock(&state);
    assert!(filled(&state), "a high baseline");
    // ... on a low one it does.
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.baseline = Some(low);
        rt.engine.count_nitrogen_pass_for_test();
    }
    tick_lock(&state);
    assert!(!filled(&state));
}

/// Review M3: the operator's reset of the operation checks takes the tank as
/// checked empty again (`filled` clears).
#[tokio::test]
async fn the_operation_checks_reset_clears_the_fill_since_the_tank_was_empty() {
    // HITL uses no operational qualification: its reset is refused there.
    if crate::runtime_mode::is_hitl() {
        return;
    }
    let (dir, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.operational.path = Some(dir.0.join("qualification.json"));
        rt.mass_lock.set_filled_for_test(true);
    }
    let response =
        super::abort_clear::reset_qualification(axum::extract::State(state.clone()), headers).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert!(!state.gse.lock().unwrap().mass_lock.filled());
}

/// Review LOW: on an RRLS, Allow Nitrous again is served unavailable with its
/// reason (the main station allows it), even with the release met.
#[tokio::test]
async fn allow_nitrous_again_is_unavailable_on_an_rrls() {
    // The role is fixed per process: the RRLS case runs in a child.
    const MARKER: &str = "GS_FILL_LIMIT_RRLS_CHILD";
    if std::env::var_os(MARKER).is_none() {
        let case = "gse::fill_safety_tests::allow_nitrous_again_is_unavailable_on_an_rrls";
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", case, "--nocapture", "--test-threads=1"])
            .env(MARKER, "1")
            .env("GS_RRLS_ROLE", "rrls")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored"),
            "RRLS subprocess failed: {stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    assert!(crate::rrls::is_rrls());
    let (state, _rx) = station().await;
    mass_lock::trip_for_test(&state, 9.0);
    state.gse.lock().unwrap().test_now_ms = Some(10_000);
    mass_lock::release_for_test(&state);
    let served = mass_lock::status(&state.gse.lock().unwrap());
    assert_eq!(served["release_ready"], true);
    assert_eq!(served["reopen"]["shown"], true);
    assert_eq!(served["reopen"]["available"], false);
    assert_eq!(
        served["reopen"]["unavailable_reason"],
        mass_lock::REOPEN_RRLS
    );
    // The switch too: its route refuses on an RRLS.
    assert_eq!(served["switch"]["available"], false);
    assert_eq!(
        served["switch"]["unavailable_reason"],
        mass_lock::IGNORE_RRLS
    );
}

async fn switch_on(state: &Arc<AppState>, headers: &axum::http::HeaderMap) {
    let response = mass_lock::ignore_route(
        axum::extract::State(state.clone()),
        headers.clone(),
        axum::Json(mass_lock::IgnoreRequest { ignore: true }),
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
}

/// Coordinator review: a switch turned on only because the cell could not be
/// watched (no lock, no fill session) says so, and ends by itself once the
/// cell is watched again.
#[tokio::test]
async fn an_ignore_for_an_unwatched_cell_ends_once_the_cell_is_watched_again() {
    let (_dir, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let served = mass_lock::status(&state.gse.lock().unwrap());
    assert_eq!(served["switch"]["available"], true);
    let message = served["switch"]["confirm"]["message"].as_str().unwrap();
    assert!(!message.contains("for this fill"), "{message}");
    assert!(
        message.contains("until the cell is watched again"),
        "{message}"
    );
    switch_on(&state, &headers).await;
    // Still unwatched: it stays on.
    tick_lock(&state);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_some());
    // Watched again: it ends by itself.
    mass_lock::watch_for_test(&state, 4.0);
    tick_lock(&state);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_none());
}

/// ... unless a fill started first: the switch is then that fill's.
#[tokio::test]
async fn an_ignore_for_an_unwatched_cell_becomes_the_fills_once_a_fill_starts() {
    let (_dir, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    switch_on(&state, &headers).await;
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    tick_lock(&state);
    mass_lock::watch_for_test(&state, 4.0);
    tick_lock(&state);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_some());
    // The fill's confirmation text, for a switch turned on during a fill.
    state.gse.lock().unwrap().mass_lock.end_ignore();
    let served = mass_lock::status(&state.gse.lock().unwrap());
    let message = served["switch"]["confirm"]["message"].as_str().unwrap();
    assert!(message.contains("for this fill"), "{message}");
}

/// Coordinator review: a cell that comes back with a reading at the limit is
/// watched and locks at once; the switch that was on only because the cell
/// could not be watched ends (a lock does not make it a fill's).
#[tokio::test]
async fn an_ignore_for_an_unwatched_cell_ends_when_the_cell_returns_at_the_limit() {
    let (_dir, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    switch_on(&state, &headers).await;
    mass_lock::trip_for_test(&state, 9.0);
    mass_lock::watch_for_test(&state, 9.0);
    assert!(state.gse.lock().unwrap().mass_lock.locked());
    tick_lock(&state);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_none());
}

/// Coordinator review (minor): on an RRLS the fill-start refusal does not
/// point at the ignore switch (it is the main station's).
#[tokio::test]
async fn the_unwatched_start_refusal_has_no_switch_hint_on_an_rrls() {
    const MARKER: &str = "GS_FILL_LIMIT_HINT_RRLS_CHILD";
    if std::env::var_os(MARKER).is_none() {
        let case =
            "gse::fill_safety_tests::the_unwatched_start_refusal_has_no_switch_hint_on_an_rrls";
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", case, "--nocapture", "--test-threads=1"])
            .env(MARKER, "1")
            .env("GS_RRLS_ROLE", "rrls")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            result.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored"),
            "RRLS subprocess failed: {stdout}\n{}",
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let (state, _rx) = station().await;
    let reason = mass_lock::refusal_now(&state, &TelemetryCommand::StartFill);
    assert_eq!(reason, Some(mass_lock::START_NOT_WATCHED_RRLS));
    assert!(!reason.unwrap().contains("Ignore"));
}
