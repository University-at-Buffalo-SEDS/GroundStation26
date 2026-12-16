use super::*;

const TARGET: f32 = 5.0;

fn sample(value: f32, at_ms: u64) -> Option<Sample> {
    Some(Sample { value, at_ms })
}
fn valve(open: bool, at_ms: u64) -> Option<ValveState> {
    Some(ValveState { open, at_ms })
}
fn obs(now: u64, engine: EngineView, mass: f32, psi: f32) -> Observation {
    Observation {
        now_ms: now,
        engine,
        abort: false,
        mass: sample(mass, now),
        pressure: sample(psi, now),
        vent: valve(false, now),
        dump: valve(false, now),
    }
}
fn started() -> Controller {
    Controller::start(0, TARGET, EmptyRule::default()).unwrap()
}
/// Closing -> StartingFill -> Filling, at t = 1 s.
fn filling() -> Controller {
    let mut c = started();
    assert!(c.tick(obs(200, EngineView::Idle, 0.0, 0.0)).is_empty());
    assert_eq!(c.state(), State::StartingFill);
    c.tick(obs(1_000, EngineView::Filling, 0.0, 0.0));
    assert_eq!(c.state(), State::Filling);
    c
}
fn holding() -> Controller {
    let mut c = filling();
    c.tick(obs(60_000, EngineView::Filling, 4.9, 700.0));
    c.fill_completed(61_000, Some(TARGET), Some(700.0));
    assert_eq!(c.state(), State::HoldFull);
    c
}
fn dumping() -> Controller {
    let mut c = holding();
    c.tick(obs(62_000, EngineView::FillPaused, TARGET, 700.0));
    c.open_dump(63_000).unwrap();
    assert_eq!(c.state(), State::Dumping);
    c
}
fn aborted() -> Controller {
    let mut c = dumping();
    let mut o = obs(64_000, EngineView::Fault, 4.0, 500.0);
    o.abort = true;
    c.tick(o);
    assert_eq!(c.state(), State::AbortedRecording);
    c
}
/// Every non-terminal state, reached through its real transitions.
fn each_state() -> Vec<(State, Controller)> {
    vec![
        (State::Closing, started()),
        (State::StartingFill, {
            let mut c = started();
            c.tick(obs(200, EngineView::Idle, 0.0, 0.0));
            c
        }),
        (State::Filling, filling()),
        (State::HoldFull, holding()),
        (State::Dumping, dumping()),
        (State::AbortedRecording, aborted()),
    ]
}
/// Ticks every 100 ms from `from` to `to` with the given readings.
fn run(c: &mut Controller, from: u64, to: u64, engine: EngineView, mass: f32, psi: f32) {
    let mut now = from;
    while now <= to && !c.state().terminal() {
        c.tick(obs(now, engine, mass, psi));
        now += 100;
    }
}
/// Like [`run`] with a little load-cell noise.
fn run_noisy(c: &mut Controller, from: u64, to: u64, mass: f32, psi: f32) {
    let mut now = from;
    let mut i = 0u32;
    while now <= to && !c.state().terminal() {
        let noise = if i % 2 == 0 { 0.0 } else { 0.004 };
        let psi_noise = if i % 2 == 0 { 0.0 } else { 0.05 };
        c.tick(obs(
            now,
            EngineView::Relieving,
            mass + noise,
            psi + psi_noise,
        ));
        now += 100;
        i += 1;
    }
}

#[test]
fn start_refuses_bad_target_and_rule() {
    assert!(Controller::start(0, 0.0, EmptyRule::default()).is_err());
    assert!(Controller::start(0, f32::NAN, EmptyRule::default()).is_err());
    let bad = EmptyRule {
        hold_ms: 100,
        ..EmptyRule::default()
    };
    assert!(Controller::start(0, TARGET, bad).is_err());
    let c = started();
    assert_eq!(c.state(), State::Closing);
    assert_eq!(CLOSE_RELIEF, [(1, false), (2, false)]);
}

#[test]
fn default_rule_is_point_one_kg_five_psi_ten_seconds() {
    let rule = EmptyRule::default();
    assert_eq!(
        (
            rule.mass_kg,
            rule.pressure_psi,
            rule.hold_ms,
            rule.fault_mass_kg
        ),
        (0.10, 5.0, 10_000, -0.5)
    );
    assert!(rule.validate().is_ok());
    for fault_mass_kg in [0.1, -5.1, f32::NAN] {
        let bad = EmptyRule {
            fault_mass_kg,
            ..EmptyRule::default()
        };
        assert!(bad.validate().is_err(), "{fault_mass_kg}");
    }
}

#[test]
fn large_negative_mass_with_a_floating_pt_is_a_fault_not_empty() {
    // A faulty cell at -3 kg and the floating VB PT reading about 0 psi
    // (with noise on both) must never be declared empty.
    for build in [dumping as fn() -> Controller, aborted] {
        let mut c = build();
        let mut now = 64_100;
        let mut i = 0u32;
        let mut warnings = 0;
        while now < 300_000 {
            let n = if i % 2 == 0 { 0.0 } else { 0.01 };
            let notices = c.tick(obs(now, EngineView::Relieving, -3.0 + n, 0.2 + n));
            warnings += notices
                .iter()
                .filter(|n| matches!(n, Notice::Warning(t) if t.contains("fault limit")))
                .count();
            now += 100;
            i += 1;
        }
        assert!(!c.state().terminal(), "{:?}", c.state());
        assert!(matches!(
            c.sensor_fault(),
            Some(SensorFault::MassBelowLimit { limit_kg, .. }) if limit_kg == -0.5
        ));
        assert!(
            c.sensor_fault()
                .unwrap()
                .text()
                .contains("Empty is not declared")
        );
        assert_eq!(warnings, 1, "the fault is announced once");
        assert!(!c.drift_prompt());
        // Just above the limit is a plausible reading again: the fault clears
        // and a normal hold can complete.
        run_noisy(&mut c, 300_000, 320_000, -0.4, 0.2);
        assert_eq!(c.sensor_fault(), None);
        assert_eq!(c.state(), State::Empty);
    }
    // The limit is a rule value.
    let rule = EmptyRule {
        fault_mass_kg: -2.0,
        ..EmptyRule::default()
    };
    let mut c = Controller::start(0, TARGET, rule).unwrap();
    c.tick(obs(200, EngineView::Idle, 0.0, 0.0));
    c.tick(obs(1_000, EngineView::Filling, 0.0, 0.0));
    c.fill_completed(2_000, Some(TARGET), Some(700.0));
    c.open_dump(3_000).unwrap();
    run_noisy(&mut c, 3_100, 30_000, -1.5, 0.2);
    assert_eq!(c.state(), State::Empty);
}

#[test]
fn frozen_pressure_is_never_empty() {
    // Noisy mass inside the rule, but the pressure is bit-identical over the
    // whole hold: a dead or floating transducer.
    let mut c = dumping();
    let mut now = 64_000;
    let mut i = 0u32;
    while now < 200_000 {
        let n = if i % 2 == 0 { 0.0 } else { 0.004 };
        c.tick(obs(now, EngineView::Relieving, 0.02 + n, 0.0));
        now += 100;
        i += 1;
    }
    assert_eq!(c.state(), State::Dumping);
    assert!(c.pressure_frozen());
    assert!(!c.mass_frozen());
    assert_eq!(c.sensor_fault(), Some(SensorFault::PressureFrozen));
    // Once the pressure moves again a fresh hold can complete.
    run_noisy(&mut c, 200_000, 215_000, 0.02, 0.5);
    assert_eq!(c.state(), State::Empty);
    assert_eq!(c.sensor_fault(), None);
}

#[test]
fn closing_waits_for_both_fresh_closed_reports() {
    let mut c = started();
    let mut o = obs(100, EngineView::Idle, 0.0, 0.0);
    o.dump = valve(true, 100);
    c.tick(o);
    assert_eq!(c.state(), State::Closing);
    let mut o = obs(200, EngineView::Idle, 0.0, 0.0);
    o.vent = None;
    c.tick(o);
    assert_eq!(c.state(), State::Closing);
    // A closed report older than the report window does not count.
    let mut o = obs(9_000, EngineView::Idle, 0.0, 0.0);
    o.vent = valve(false, 9_000 - VALVE_REPORT_FRESH_MS - 1);
    c.tick(o);
    assert_eq!(c.state(), State::Closing);
    c.tick(obs(9_100, EngineView::Idle, 0.0, 0.0));
    assert_eq!(c.state(), State::StartingFill);
    assert_eq!(c.timeline.closed_ms, Some(9_100));
}

#[test]
fn closing_fails_after_ten_seconds_with_a_clear_reason() {
    let mut c = started();
    let mut o = obs(CLOSE_CONFIRM_MS - 1, EngineView::Idle, 0.0, 0.0);
    o.vent = valve(true, o.now_ms);
    assert!(c.tick(o).is_empty());
    o.now_ms = CLOSE_CONFIRM_MS;
    let notices = c.tick(o);
    assert_eq!(c.state(), State::Failed);
    assert!(c.reason().unwrap().contains("did not both report closed"));
    assert!(matches!(&notices[0], Notice::Warning(w) if w.contains("the fill was not begun")));
}

#[test]
fn starting_fill_fails_when_the_fill_never_begins_or_is_refused() {
    let mut c = started();
    c.tick(obs(100, EngineView::Idle, 0.0, 0.0));
    c.tick(obs(100 + FILL_BEGIN_MS, EngineView::Idle, 0.0, 0.0));
    assert_eq!(c.state(), State::Failed);

    let mut c = started();
    c.tick(obs(100, EngineView::Idle, 0.0, 0.0));
    let notices = c.fill_refused(200, "permission denied");
    assert_eq!(c.state(), State::Failed);
    assert!(c.reason().unwrap().contains("permission denied"));
    assert_eq!(notices.len(), 1);
    // Once filling, a late refusal changes nothing.
    let mut c = filling();
    assert!(c.fill_refused(2_000, "late").is_empty());
    assert_eq!(c.state(), State::Filling);
}

#[test]
fn fill_completion_holds_full_and_never_dumps_by_itself() {
    let mut c = holding();
    assert_eq!(c.timeline.full_ms, Some(61_000));
    assert_eq!(c.timeline.mass_at_full_kg, Some(TARGET));
    // Hours at the hold: nothing changes, no notice, no timeout short of 6 h.
    run(
        &mut c,
        62_000,
        62_000 + 2 * 3_600_000,
        EngineView::FillPaused,
        TARGET,
        700.0,
    );
    assert_eq!(c.state(), State::HoldFull);
    assert_eq!(c.phase_warning(), None);
}

#[test]
fn fill_completed_outside_filling_is_ignored() {
    let mut c = holding();
    c.fill_completed(70_000, Some(1.0), None);
    assert_eq!(c.timeline.full_ms, Some(61_000));
    let mut c = started();
    c.fill_completed(10, Some(1.0), None);
    assert_eq!(c.state(), State::Closing);
}

#[test]
fn open_dump_is_accepted_only_at_the_hold() {
    for (state, mut c) in each_state() {
        let result = c.open_dump(100_000);
        assert_eq!(result.is_ok(), state == State::HoldFull, "{state:?}");
    }
    let c = dumping();
    assert_eq!(c.dump_by(), Some(DumpBy::Operator));
    assert_eq!(c.timeline.mass_at_dump_kg, Some(TARGET));
}

#[test]
fn cancel_or_fault_during_fill_or_hold_records_the_dump() {
    let mut c = filling();
    c.tick(obs(2_000, EngineView::Relieving, 2.0, 400.0));
    assert_eq!(
        (c.state(), c.dump_by()),
        (State::Dumping, Some(DumpBy::Cancel))
    );
    let mut c = filling();
    c.tick(obs(2_000, EngineView::Fault, 2.0, 400.0));
    assert_eq!(
        (c.state(), c.dump_by()),
        (State::Dumping, Some(DumpBy::FillFault))
    );
    let mut c = holding();
    c.tick(obs(62_000, EngineView::Relieving, TARGET, 700.0));
    assert_eq!(
        (c.state(), c.dump_by()),
        (State::Dumping, Some(DumpBy::Cancel))
    );
}

#[test]
fn a_manual_dump_press_at_the_hold_counts_as_the_dump_press() {
    let mut c = holding();
    let mut o = obs(62_000, EngineView::FillPaused, TARGET, 700.0);
    o.dump = valve(true, 62_000);
    c.tick(o);
    assert_eq!(
        (c.state(), c.dump_by()),
        (State::Dumping, Some(DumpBy::ManualDump))
    );
    // A stale open report does not.
    let mut c = holding();
    let mut o = obs(70_000, EngineView::FillPaused, TARGET, 700.0);
    o.dump = valve(true, 70_000 - VALVE_REPORT_FRESH_MS - 1);
    c.tick(o);
    assert_eq!(c.state(), State::HoldFull);
}

#[test]
fn pause_during_fill_stays_filling_and_resume_continues() {
    let mut c = filling();
    run(&mut c, 2_000, 5_000, EngineView::FillPaused, 2.0, 400.0);
    assert_eq!(c.state(), State::Filling);
    run(&mut c, 5_100, 6_000, EngineView::Filling, 2.5, 450.0);
    assert_eq!(c.state(), State::Filling);
    // A top-up press at the hold returns to filling.
    let mut c = holding();
    c.tick(obs(62_000, EngineView::Filling, TARGET, 700.0));
    assert_eq!(c.state(), State::Filling);
}

#[test]
fn abort_in_every_state_records_and_sends_nothing() {
    for (state, mut c) in each_state() {
        let mut o = obs(100_000, EngineView::Fault, 3.0, 300.0);
        o.abort = true;
        let notices = c.tick(o);
        assert_eq!(c.state(), State::AbortedRecording, "{state:?}");
        if state != State::AbortedRecording {
            assert_eq!(c.aborted_from(), Some(state));
            assert!(matches!(&notices[0], Notice::Warning(w) if w.contains("sends nothing")));
        }
        // Further ticks with the latch held keep recording.
        c.tick(o);
        assert_eq!(c.state(), State::AbortedRecording);
        assert!(c.open_dump(100_100).is_err());
    }
}

#[test]
fn aborted_recording_reaches_empty_or_is_ended() {
    let mut c = aborted();
    let mut now = 65_000;
    let mut i = 0;
    while !c.state().terminal() && now < 200_000 {
        let mut o = obs(
            now,
            EngineView::Fault,
            if i % 2 == 0 { 0.02 } else { 0.03 },
            if i % 2 == 0 { 1.0 } else { 1.1 },
        );
        o.abort = true;
        c.tick(o);
        now += 100;
        i += 1;
    }
    assert_eq!(c.state(), State::Empty);
    let mut c = aborted();
    c.end(70_000, EngineView::Fault).unwrap();
    assert_eq!(c.state(), State::Ended);
}

#[test]
fn link_loss_in_every_state_never_declares_empty() {
    // Link loss: no fresh readings at all (and later the abort latch).
    for (state, mut c) in each_state() {
        let mut now = 100_000;
        while now < 100_000 + 60_000 {
            let o = Observation {
                now_ms: now,
                engine: EngineView::Relieving,
                abort: false,
                mass: sample(0.0, 90_000),
                pressure: sample(0.0, 90_000),
                vent: None,
                dump: None,
            };
            c.tick(o);
            now += 200;
        }
        assert!(!matches!(c.state(), State::Empty), "{state:?}");
        assert!(!c.mass_available() && !c.pressure_available());
        if matches!(state, State::Closing | State::StartingFill) {
            assert_eq!(c.state(), State::Failed);
        }
    }
}

#[test]
fn stale_or_dead_sensors_never_count_as_empty() {
    // Missing mass.
    let mut c = dumping();
    let mut now = 64_000;
    while now < 200_000 {
        let mut o = obs(now, EngineView::Relieving, 0.0, 0.0);
        o.mass = None;
        c.tick(o);
        now += 100;
    }
    assert_eq!(c.state(), State::Dumping);
    // Stale pressure (older than the 500 ms gap).
    let mut c = dumping();
    let mut now = 64_000;
    while now < 200_000 {
        let mut o = obs(now, EngineView::Relieving, 0.0, 0.0);
        o.pressure = sample(0.0, now - SAMPLE_GAP_MS - 1);
        c.tick(o);
        now += 100;
    }
    assert_eq!(c.state(), State::Dumping);
    // NaN mass.
    let mut c = dumping();
    run(
        &mut c,
        64_000,
        200_000,
        EngineView::Relieving,
        f32::NAN,
        0.0,
    );
    assert_eq!(c.state(), State::Dumping);
    // A frozen (bit-identical) mass over the whole hold is a dead input.
    let mut c = dumping();
    run(&mut c, 64_000, 200_000, EngineView::Relieving, 0.05, 0.0);
    assert_eq!(c.state(), State::Dumping);
    assert!(c.mass_frozen());
}

#[test]
fn gaps_between_samples_restart_the_hold() {
    let mut c = dumping();
    // Samples 700 ms apart: each tick may still look fresh, but the gap
    // between captures exceeds 500 ms, so the hold never completes.
    let mut now = 64_000;
    let mut captured = now;
    let mut i = 0;
    while now < 200_000 {
        if now - captured >= 700 {
            captured = now;
            i += 1;
        }
        let m = if i % 2 == 0 { 0.02 } else { 0.03 };
        let mut o = obs(now, EngineView::Relieving, m, 1.0);
        o.mass = sample(m, captured);
        c.tick(o);
        now += 100;
    }
    assert_eq!(c.state(), State::Dumping);
}

#[test]
fn empty_needs_both_thresholds_for_the_full_hold() {
    let mut c = dumping();
    run_noisy(&mut c, 64_000, 73_900, 0.05, 1.0);
    assert_eq!(c.state(), State::Dumping);
    // Pressure above 5 psi resets the hold.
    run_noisy(&mut c, 74_000, 74_000, 0.05, 6.0);
    run_noisy(&mut c, 74_100, 84_000, 0.05, 1.0);
    assert_eq!(c.state(), State::Dumping);
    run_noisy(&mut c, 84_100, 84_300, 0.05, 1.0);
    assert_eq!(c.state(), State::Empty);
    assert!(c.timeline.ended_ms.is_some());
    assert!(c.reason().unwrap().contains("empty rule"));
    // Mass above the threshold never reaches empty.
    let mut c = dumping();
    run_noisy(&mut c, 64_000, 100_000, 0.2, 1.0);
    assert_eq!(c.state(), State::Dumping);
}

#[test]
fn empty_is_terminal_and_sends_nothing_further() {
    let mut c = dumping();
    run_noisy(&mut c, 64_000, 90_000, 0.0, 0.0);
    assert_eq!(c.state(), State::Empty);
    assert!(
        c.tick(obs(91_000, EngineView::Relieving, 3.0, 300.0))
            .is_empty()
    );
    assert_eq!(c.state(), State::Empty);
    assert!(c.end(92_000, EngineView::Relieving).is_err());
    assert_eq!(c.timeline.final_mass_kg.map(|m| m < 0.1), Some(true));
    assert!(c.dump_rate_kg_s().unwrap() > 0.0);
}

#[test]
fn drift_prompts_the_operator_after_two_minutes() {
    let mut c = dumping();
    let mut notices = Vec::new();
    let mut now = 64_000;
    while now <= 64_000 + DRIFT_MS + 200 {
        notices.extend(c.tick(obs(now, EngineView::Relieving, 0.8, 0.5)));
        now += 100;
    }
    assert!(c.drift_prompt());
    assert_eq!(c.state(), State::Dumping);
    assert!(
        notices
            .iter()
            .any(|n| matches!(n, Notice::Info(t) if t.contains("End test?")))
    );
    c.end(now, EngineView::Relieving).unwrap();
    assert_eq!(c.state(), State::Ended);
    assert!(c.reason().unwrap().contains("pressure reached zero"));
}

#[test]
fn twenty_minute_warning_for_the_fill_phase() {
    let mut c = filling();
    let mut notices = c.tick(obs(
        1_000 + PHASE_WARNING_MS - 1,
        EngineView::Filling,
        3.0,
        600.0,
    ));
    assert!(notices.is_empty());
    notices = c.tick(obs(
        1_000 + PHASE_WARNING_MS,
        EngineView::FillPaused,
        3.0,
        600.0,
    ));
    assert!(matches!(&notices[0], Notice::Warning(w) if w.contains("fill has taken more than 20")));
    assert!(c.phase_warning().is_some());
    // Once only, and it moves nothing.
    assert!(
        c.tick(obs(
            1_000 + PHASE_WARNING_MS + 500,
            EngineView::Filling,
            3.0,
            600.0
        ))
        .is_empty()
    );
    assert_eq!(c.state(), State::Filling);
}

#[test]
fn twenty_minute_warning_for_the_dump_phase() {
    let mut c = dumping();
    let mut warned = 0;
    let mut now = 63_000;
    while now <= 63_000 + PHASE_WARNING_MS + 1_000 {
        warned += c
            .tick(obs(now, EngineView::Relieving, 2.0, 100.0))
            .iter()
            .filter(
                |n| matches!(n, Notice::Warning(w) if w.contains("dump has taken more than 20")),
            )
            .count();
        now += 1_000;
    }
    assert_eq!(warned, 1);
    assert_eq!(c.state(), State::Dumping);
    assert!(c.phase_warning().unwrap().contains("dump"));
}

#[test]
fn six_hour_limit_times_out_from_every_state() {
    for (state, mut c) in each_state() {
        let notices = c.tick(obs(MAX_RUN_MS, EngineView::FillPaused, 1.0, 10.0));
        assert_eq!(c.state(), State::TimedOut, "{state:?}");
        assert!(matches!(&notices[0], Notice::Warning(w) if w.contains("nothing was sent")));
    }
}

#[test]
fn end_test_rules_in_every_state() {
    for (state, mut c) in each_state() {
        let engine = if state == State::Filling {
            EngineView::Filling
        } else {
            EngineView::FillPaused
        };
        let result = c.end(200_000, engine);
        match state {
            State::Filling => {
                assert!(result.is_err());
                c.end(200_000, EngineView::FillPaused).unwrap();
                assert_eq!(c.state(), State::Cancelled);
            }
            State::StartingFill => {
                assert!(result.is_err());
                assert_eq!(c.state(), State::StartingFill);
            }
            State::Closing | State::HoldFull => {
                assert_eq!(c.state(), State::Cancelled, "{state:?}");
            }
            State::Dumping | State::AbortedRecording => assert_eq!(c.state(), State::Ended),
            _ => unreachable!(),
        }
    }
}

#[test]
fn end_is_not_stuck_when_the_fill_stopped_by_itself() {
    let mut c = filling();
    assert!(c.end(70_000, EngineView::Filling).is_err());
    c.end(70_000, EngineView::Idle).unwrap();
    assert_eq!(c.state(), State::Cancelled);
}

#[test]
fn restart_interrupts_and_never_resumes() {
    for (state, mut c) in each_state() {
        c.interrupt(300_000);
        assert_eq!(c.state(), State::Interrupted, "{state:?}");
        c.tick(obs(300_100, EngineView::Filling, 1.0, 1.0));
        assert_eq!(c.state(), State::Interrupted);
    }
    let mut c = dumping();
    run_noisy(&mut c, 64_000, 90_000, 0.0, 0.0);
    c.interrupt(91_000);
    assert_eq!(c.state(), State::Empty);
}

#[test]
fn fill_rate_and_series_are_recorded() {
    let mut c = filling();
    run(&mut c, 1_100, 50_000, EngineView::Filling, 2.0, 500.0);
    c.fill_completed(51_000, Some(TARGET), Some(700.0));
    let rate = c.fill_rate_kg_s().unwrap();
    assert!((rate - TARGET / 50.0).abs() < 0.01, "{rate}");
    assert!(c.series().len() >= 49);
    assert!(c.series().windows(2).all(|w| w[1].t_s > w[0].t_s));
    assert_eq!(c.timeline.peak_pressure_psi, Some(500.0));
}

#[test]
fn the_supervisor_has_no_valve_output() {
    // Structural: tick, end, open_dump and fill_completed return no valve
    // effects; the only valve list is the confirmed Start's close.
    let mut c = holding();
    let _: Vec<Notice> = c.tick(obs(62_000, EngineView::FillPaused, TARGET, 700.0));
    let _: Result<(), &str> = c.open_dump(63_000);
    assert!(
        CLOSE_RELIEF
            .iter()
            .all(|(index, open)| !open && matches!(index, 1 | 2))
    );
}
