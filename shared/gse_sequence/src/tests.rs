use super::*;
#[test]
fn fresh_defaults_use_requested_targets_without_inventing_hardware_limits() {
    let config = Config::default();
    let plan = config.nitrogen_plan().unwrap();
    assert_eq!(config.nitrogen_target_psi, 500.0);
    assert_eq!(plan.len(), 10);
    assert_eq!(plan.first().unwrap().target_psi, 50.0);
    assert_eq!(plan.last().unwrap().target_psi, 500.0);
    assert_eq!(Engine::default().nitrous_target_psi, 750.0);
    assert!(config.pressure_ceiling_psi.is_none());
    assert!(config.turbocharge_max_added_mass_kg.is_none());
    assert!(config.cold_flow_target_psi.is_none());
}
#[test]
fn saved_low_pressure_limits_are_preserved_and_missing_target_requires_review() {
    let complete: Config = serde_json::from_str(
        r#"{"nitrogen_target_psi":120,"pressure_ceiling_psi":200,"maximum_zero_offset_psi":8}"#,
    )
    .unwrap();
    assert_eq!(complete.nitrogen_target_psi, 120.0);
    assert_eq!(complete.pressure_ceiling_psi, Some(200.0));
    assert!(complete.validate_settings().is_ok());
    let partial: Config =
        serde_json::from_str(r#"{"pressure_ceiling_psi":200,"maximum_zero_offset_psi":8}"#)
            .unwrap();
    assert_eq!(partial.nitrogen_target_psi, 500.0);
    assert_eq!(partial.pressure_ceiling_psi, Some(200.0));
    assert_eq!(partial.maximum_zero_offset_psi, Some(8.0));
    assert!(
        partial.validate_settings().is_err(),
        "missing legacy target must not raise the saved hardware ceiling"
    );
}
#[test]
fn a_refused_fill_names_the_missing_step() {
    let mut rig = Rig::new();
    rig.engine.nitrous_target_psi = 100.0;
    // Fresh station: the nitrogen test has not passed.
    let error = rig
        .engine
        .request(Action::StartFill, rig.input())
        .unwrap_err();
    assert!(error.contains("pass the nitrogen test"), "{error}");
    // Overridden, but the sequence is not at Passed or Paused.
    rig.engine.status.nitrogen_overridden = true;
    let error = rig
        .engine
        .request(Action::StartFill, rig.input())
        .unwrap_err();
    assert!(error.contains("sequence is Idle"), "{error}");
    // Self-test without the dry confirmation.
    rig.engine.config.dry_self_test_confirmed = false;
    let error = rig
        .engine
        .request(Action::SelfTest, rig.input())
        .unwrap_err();
    assert!(error.contains("Unlock dry valve self-test"), "{error}");
}
struct Rig {
    engine: Engine,
    now: u64,
    pressure: f32,
    /// How old each tick's pressure sample already is.
    pressure_age_ms: u64,
    valves: [bool; 5],
}
impl Rig {
    fn new() -> Self {
        let engine = Engine {
            config: Config {
                cold_flow_target_psi: None,
                nitrogen_target_psi: 120.0,
                nitrogen_steps: Vec::new(),
                fill_overfill_kg: 0.05,
                fill_tolerance_kg: 0.07,
                fill_settle_ms: 3000,
                turbocharge_max_added_mass_kg: None,
                turbocharge_pressure_deadband_psi: 12.,
                pressure_step_psi: 50.0,
                pressure_ceiling_psi: Some(200.0),
                maximum_zero_offset_psi: Some(8.0),
                dry_self_test_confirmed: true,
                grouped_panel: true,
                ..Config::default()
            },
            ..Engine::default()
        };
        Self {
            engine,
            now: 100,
            pressure: 5.0,
            pressure_age_ms: 0,
            valves: RELIEVED,
        }
    }
    fn input(&self) -> Inputs {
        Inputs {
            now_ms: self.now,
            pressure: Some(Sample {
                value: self.pressure,
                at_ms: self.now - self.pressure_age_ms,
            }),
            valves: std::array::from_fn(|i| {
                Some(ValveState {
                    open: self.valves[i],
                    at_ms: self.now,
                })
            }),
            interlock: true,
            prelaunch: true,
        }
    }
    fn effects(&mut self, effects: Effects) {
        for (i, open) in effects.valves {
            self.valves[i] = open;
        }
    }
    fn request(&mut self, action: Action) {
        let effects = self.engine.request(action, self.input()).unwrap();
        self.effects(effects);
    }
    fn tick(&mut self) {
        self.tick_by(100);
    }
    fn tick_by(&mut self, ms: u64) {
        self.now += ms;
        let effects = self.engine.tick(self.input());
        self.effects(effects);
    }
    /// The operator's Dump choice at a nitrogen-test hold.
    fn dump(&mut self) {
        let effects = self.engine.dump_test_hold(self.input()).unwrap();
        self.effects(effects);
    }
    fn until(&mut self, phase: Phase) {
        for _ in 0..1000 {
            if self.engine.status.phase == phase
                && self.engine.self_pending == 0
                && self.engine.self_waiting.is_none()
            {
                return;
            }
            self.tick();
        }
        panic!("did not reach {phase:?}: {:?}", self.engine.status);
    }
    fn baseline(&mut self) {
        self.request(Action::NitrogenTest);
        self.until(Phase::Baseline);
        for i in 0..50 {
            self.pressure = if i % 2 == 0 { 3.0 } else { 7.0 };
            self.tick();
        }
        self.pressure = 5.0;
    }
}
#[test]
fn startup_relief_and_filled_restart_do_not_replay_a_sequence() {
    for (hold_filled, desired, settled) in [
        (false, RELIEVED, Phase::Cancelled),
        (true, CLOSED, Phase::Paused),
    ] {
        let mut rig = Rig::new();
        rig.valves = std::array::from_fn(|i| !desired[i]);
        let effects = rig.engine.prepare_startup(rig.now, hold_filled);
        rig.effects(effects);
        rig.until(settled);
        assert_eq!(rig.valves, desired);
        for _ in 0..100 {
            rig.tick();
            assert_eq!(rig.engine.status.phase, settled);
            assert_eq!(rig.valves, desired);
        }
    }
}
#[test]
fn missing_limits_prevent_automatic_actions() {
    assert!(Config::default().validate().is_err());
    let mut rig = Rig::new();
    rig.engine.config.pressure_ceiling_psi = None;
    assert!(rig.engine.allows(Action::NitrogenTest, rig.input()));
    rig.engine.config.maximum_zero_offset_psi = None;
    assert!(!rig.engine.allows(Action::NitrogenTest, rig.input()));
}
#[test]
fn relative_pressure_limits_fault_at_boundary_and_close_supplies() {
    for (nitrous, target, margin) in [(false, 120.0, 100.0), (true, 745.0, 50.0)] {
        let mut rig = Rig::new();
        rig.engine.config.pressure_ceiling_psi = None;
        rig.engine.nitrous_session = nitrous;
        rig.engine.nitrous_target_psi = target;
        rig.engine.status.phase = Phase::Paused;
        rig.pressure = target + margin - 0.5;
        rig.tick();
        assert_eq!(rig.engine.status.phase, Phase::Paused);
        rig.pressure = target + margin;
        rig.tick();
        assert_eq!(rig.engine.status.phase, Phase::Fault);
        assert_eq!(rig.valves, RELIEVED);
    }
}
#[test]
fn lower_hardware_cap_and_invalid_targets_cannot_be_bypassed() {
    let config = Config {
        pressure_ceiling_psi: Some(180.0),
        ..Config::default()
    };
    assert_eq!(config.pressure_limit(120.0, 100.0).unwrap(), 180.0);
    assert_eq!(config.pressure_limit(745.0, 50.0).unwrap(), 180.0);
    for target in [f32::NAN, f32::INFINITY, -1.0, 0.0] {
        assert!(config.pressure_limit(target, 50.0).is_err());
    }
    let mut rig = Rig::new();
    rig.engine.nitrous_session = true;
    rig.engine.status.phase = Phase::Filling;
    rig.pressure = 200.0;
    rig.tick();
    assert_eq!(rig.engine.status.phase, Phase::Fault);
    assert_eq!(rig.valves, RELIEVED);
}
#[test]
fn zero_centered_three_psi_noise_is_measured() {
    let mut rig = Rig::new();
    rig.engine.config.maximum_zero_offset_psi = Some(3.0);
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    rig.until(Phase::Baseline);
    for i in 0..50 {
        rig.pressure = if i % 2 == 0 { -3.0 } else { 3.0 };
        rig.tick();
    }
    let baseline = rig.engine.status.baseline.as_ref().unwrap();
    assert_eq!(baseline.average_psi, 0.0);
    assert_eq!(baseline.noise_psi, 3.0);
    assert!(baseline.is_zero(-3.0) && baseline.is_zero(3.0));
}
#[test]
fn interlock_loss_and_pressure_ceiling_close_supplies() {
    for lose_interlock in [false, true] {
        let mut rig = Rig::new();
        rig.baseline();
        rig.until(Phase::Raising);
        let mut input = rig.input();
        if lose_interlock {
            input.interlock = false;
        } else {
            input.pressure.as_mut().unwrap().value = 200.0;
        }
        let effects = rig.engine.tick(input);
        rig.effects(effects);
        assert_eq!(rig.engine.status.phase, Phase::Fault);
        assert_eq!(rig.valves, RELIEVED);
        assert!(!rig.engine.status.nitrogen_passed);
    }
}
#[test]
fn sustained_small_drop_inside_extrema_envelope_cannot_pass() {
    let mut rig = Rig::new();
    rig.baseline();
    rig.until(Phase::Raising);
    rig.pressure = 55.0;
    rig.until(Phase::Holding);
    rig.pressure = 51.0;
    rig.until(Phase::Paused);
    assert!(!rig.engine.status.nitrogen_passed);
    assert_eq!(rig.valves, CLOSED);
    rig.dump();
    rig.pressure = 5.0;
    rig.until(Phase::Cancelled);
    assert_eq!(rig.valves, RELIEVED);
    assert!(!rig.engine.active());
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    assert_eq!(rig.engine.status.phase, Phase::BaselineSetup);
}
#[test]
fn overpressure_thresholds_default_and_validate_against_tank_rating() {
    let config = Config::default();
    assert_eq!(
        (
            config.overpressure_relief_psi,
            config.overpressure_abort_psi,
            config.overpressure_pilot_ms
        ),
        (850.0, 950.0, 3000)
    );
    assert!(config.validate_overpressure().is_ok());
    let legacy: Config = serde_json::from_str(r#"{"nitrogen_target_psi":120}"#).unwrap();
    assert_eq!(legacy.overpressure_relief_psi, 850.0);
    for (relief, abort, pilot, rating) in [
        (950.0, 950.0, 3000, None),
        (960.0, 950.0, 3000, None),
        (f32::NAN, 950.0, 3000, None),
        (0.0, 950.0, 3000, None),
        (850.0, 950.0, 0, None),
        (850.0, 950.0, 3000, Some(900.0)),
        (850.0, 950.0, 3000, Some(950.0)),
    ] {
        let bad = Config {
            overpressure_relief_psi: relief,
            overpressure_abort_psi: abort,
            overpressure_pilot_ms: pilot,
            tank_rating_psi: rating,
            ..Config::default()
        };
        assert!(
            bad.validate_overpressure().is_err(),
            "{relief} {abort} {pilot} {rating:?}"
        );
        assert!(bad.validate_settings().is_err());
    }
    let rated = Config {
        tank_rating_psi: Some(1200.0),
        ..Config::default()
    };
    assert!(rated.validate_overpressure().is_ok());
}
#[test]
fn incomplete_settings_can_select_manual_panel_without_enabling_automation() {
    let config = Config {
        grouped_panel: false,
        ..Config::default()
    };
    assert!(config.validate_settings().is_ok());
    assert!(config.validate().is_err());
}
#[test]
fn noise_floor_keeps_average_and_extrema() {
    let mut rig = Rig::new();
    rig.baseline();
    let noise = rig.engine.status.baseline.as_ref().unwrap();
    assert!((noise.average_psi - 5.0).abs() < 0.01);
    assert_eq!(noise.min_psi, 3.0);
    assert_eq!(noise.max_psi, 7.0);
    assert!(noise.is_zero(3.0) && noise.is_zero(7.0));
    assert!(!noise.is_zero(8.0));
}
#[test]
fn elevated_baseline_cannot_be_learned_as_zero() {
    let mut rig = Rig::new();
    rig.pressure = 30.0;
    rig.request(Action::NitrogenTest);
    rig.until(Phase::Fault);
    assert!(!rig.engine.status.nitrogen_passed);
    assert_eq!(rig.valves, RELIEVED);
}
/// A trim pause below target must be resumable for any shortfall beyond
/// the fill tolerance; the 0.2 kg deadband only spares a completed fill.
#[test]
fn trim_pause_below_target_is_resumable_beyond_the_fill_tolerance() {
    let mut rig = Rig::new();
    rig.baseline();
    for target in [50.0, 100.0, 120.0] {
        rig.until(Phase::Raising);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        for _ in 0..50 {
            rig.tick();
        }
    }
    rig.until(Phase::Paused);
    rig.dump();
    rig.pressure = 5.0;
    rig.until(Phase::Passed);
    rig.engine.nitrous_target_psi = 140.0;
    rig.request(Action::StartFill);
    rig.until(Phase::Filling);
    let mass = |value: f32, now: u64| Some(Sample { value, at_ms: now });
    // Trim ends 0.114 kg short of a 5 kg target (tolerance 0.07 kg).
    let effects = rig
        .engine
        .pause_for_failure(rig.now, fill_trim::SETTLED_BELOW_TARGET);
    rig.effects(effects);
    rig.until(Phase::Paused);
    let short = rig
        .engine
        .fill_resume_required(rig.input(), mass(4.886, rig.now), 5.0)
        .unwrap();
    let within = rig
        .engine
        .fill_resume_required(rig.input(), mass(4.95, rig.now), 5.0)
        .unwrap();
    assert!(
        !within,
        "inside the fill tolerance there is nothing to resume"
    );
    assert!(short);
    rig.engine.legacy_resume_deadband = true;
    assert!(
        !rig.engine
            .fill_resume_required(rig.input(), mass(4.886, rig.now), 5.0)
            .unwrap(),
        "test fire keeps the 0.2 kg deadband"
    );
    rig.engine.legacy_resume_deadband = false;
    // Any other pause keeps the explicit 0.2 kg resume deadband.
    rig.request(Action::StartFill);
    rig.until(Phase::Filling);
    let effects = rig
        .engine
        .pause_for_failure(rig.now, "Fill mass did not settle");
    rig.effects(effects);
    rig.until(Phase::Paused);
    assert!(
        !rig.engine
            .fill_resume_required(rig.input(), mass(4.886, rig.now), 5.0)
            .unwrap()
    );
    assert!(
        rig.engine
            .fill_resume_required(rig.input(), mass(4.80, rig.now), 5.0)
            .unwrap()
    );
}
#[test]
fn nitrogen_steps_hold_and_dump_before_unlocking_fill() {
    let mut rig = Rig::new();
    rig.baseline();
    for target in [50.0, 100.0, 120.0] {
        rig.until(Phase::Raising);
        assert_eq!(rig.engine.status.current_step_psi, target);
        assert_eq!(rig.valves, [false, false, false, true, false]);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        assert_eq!(rig.valves, CLOSED);
        for _ in 0..49 {
            rig.tick();
            assert!(!rig.engine.status.nitrogen_passed);
        }
        rig.tick();
    }
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    rig.until(Phase::Paused);
    assert_eq!(rig.valves, CLOSED, "holds the top-step pressure");
    rig.dump();
    rig.until(Phase::Dumping);
    assert_eq!(rig.valves, RELIEVED);
    rig.pressure = 5.0;
    rig.until(Phase::Passed);
    assert!(rig.engine.status.nitrogen_passed);
    assert!(!rig.engine.allows(Action::SelfTest, rig.input()));
    // This fixture has a 200 psi hardware cap, so use a compatible fill target.
    rig.engine.nitrous_target_psi = 140.0;
    rig.request(Action::StartFill);
    rig.until(Phase::Filling);
    assert_eq!(rig.valves, [false, true, false, false, true]);
    rig.request(Action::PauseFill);
    rig.until(Phase::Paused);
    assert_eq!(rig.valves, CLOSED);
    rig.request(Action::CancelFill);
    rig.until(Phase::Cancelled);
    assert_eq!(rig.valves, RELIEVED);
}
#[test]
fn a_settled_fill_holds_closed_without_checking_the_fill_opening() {
    let mut rig = Rig::new();
    rig.engine.status.nitrogen_passed = true;
    rig.engine.status.phase = Phase::Passed;
    rig.engine.status.baseline = Some(Baseline {
        average_psi: 5.0,
        min_psi: 3.0,
        max_psi: 7.0,
        noise_psi: 2.0,
        samples: 50,
    });
    rig.engine.nitrous_target_psi = 140.0;
    rig.request(Action::StartFill);
    rig.until(Phase::Filling);
    assert_eq!(rig.valves, [false, true, false, false, true]);
    // The backend's trim controller closes every valve, then verifies.
    rig.valves = CLOSED;
    rig.now += 100;
    rig.engine
        .hold_settled_fill(rig.input(), "Fill mass settled within tolerance");
    for _ in 0..100 {
        rig.tick();
    }
    assert_eq!(rig.engine.status.phase, Phase::Paused);
    assert_eq!(rig.engine.failure(), None, "{}", rig.engine.status.message);
    assert_eq!(
        rig.engine.status.message,
        "Fill mass settled within tolerance"
    );
    assert_eq!(rig.valves, CLOSED);
    // A resume continues the same nitrous session.
    assert!(rig.engine.nitrous_session());
}
/// The station ticks the engine every 200 ms, so a one-second window
/// holds five or six pressure samples, never ten.
#[test]
fn operator_dump_ends_at_the_station_tick_rate() {
    let mut rig = Rig::new();
    rig.baseline();
    for target in [50.0, 100.0, 120.0] {
        rig.until(Phase::Raising);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        for _ in 0..50 {
            rig.tick();
        }
    }
    rig.until(Phase::Paused);
    rig.dump();
    rig.until(Phase::Dumping);
    rig.pressure = 5.0;
    for _ in 0..20 {
        rig.tick_by(200);
    }
    assert_eq!(
        rig.engine.status.phase,
        Phase::Passed,
        "{}",
        rig.engine.status.message
    );
    assert!(rig.engine.status.nitrogen_passed);
}
/// gse_flows Normal sim: each tick's sample was already ~27 ms old, so
/// the samples of the last second were 27..827 ms old and none reached
/// back the full second; the dump ended only when tick jitter lined up.
#[test]
fn operator_dump_ends_when_each_sample_lags_its_tick() {
    let mut rig = Rig::new();
    rig.baseline();
    for target in [50.0, 100.0, 120.0] {
        rig.until(Phase::Raising);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        for _ in 0..50 {
            rig.tick();
        }
    }
    rig.until(Phase::Paused);
    rig.dump();
    rig.until(Phase::Dumping);
    rig.pressure = 5.0;
    rig.pressure_age_ms = 27;
    for _ in 0..10 {
        rig.tick_by(200);
    }
    assert_eq!(
        rig.engine.status.phase,
        Phase::Passed,
        "{}",
        rig.engine.status.message
    );
}
#[test]
fn dump_to_zero_still_needs_a_full_second_in_the_zero_band() {
    let mut rig = Rig::new();
    rig.baseline();
    for target in [50.0, 100.0, 120.0] {
        rig.until(Phase::Raising);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        for _ in 0..50 {
            rig.tick();
        }
    }
    rig.until(Phase::Paused);
    // The verdict at pressure is the engine's own pass.
    assert_eq!(rig.engine.nitrogen_passes(), 1);
    rig.dump();
    rig.until(Phase::Dumping);
    for _ in 0..10 {
        rig.tick_by(200);
    }
    rig.pressure = 5.0;
    // Zero for 800 ms only.
    for _ in 0..4 {
        rig.tick_by(200);
        assert_eq!(rig.engine.status.phase, Phase::Dumping);
    }
    // A sample outside the band restarts the second.
    rig.pressure = 30.0;
    rig.tick_by(200);
    rig.pressure = 5.0;
    for _ in 0..5 {
        rig.tick_by(200);
        assert_eq!(rig.engine.status.phase, Phase::Dumping);
    }
    rig.pressure = 30.0;
    rig.tick_by(200);
    rig.pressure = 5.0;
    // Samples too sparse to show the tank stayed in the band (one every
    // 600 ms, still fresh) never end the dump.
    for _ in 0..10 {
        rig.tick_by(600);
        assert_eq!(rig.engine.status.phase, Phase::Dumping);
    }
    rig.tick_by(200);
    rig.tick_by(200);
    rig.tick_by(200);
    rig.tick_by(200);
    rig.tick_by(200);
    assert_eq!(rig.engine.status.phase, Phase::Passed);
    // So is the dump to zero.
    assert_eq!(rig.engine.nitrogen_passes(), 2);
}
#[test]
fn nitrogen_pt_overshoot_settles_then_holds_before_each_next_level() {
    let mut rig = Rig::new();
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    rig.until(Phase::Raising);
    for target in [50.0, 100.0, 120.0] {
        assert_eq!(rig.engine.status.current_step_psi, target);
        assert!(rig.valves[3]);
        // A real PT trace crosses the target between samples. Closing the
        // supply is immediate; the overshoot must not become a leak baseline.
        rig.pressure = target + 4.0;
        rig.tick();
        assert_eq!(rig.engine.status.phase, Phase::Settling);
        assert_eq!(rig.valves, CLOSED);
        for index in 0..19 {
            rig.pressure = target
                + if index < 5 {
                    3.5 - index as f32 * 0.3
                } else {
                    2.0
                };
            rig.tick();
            assert_eq!(rig.engine.status.phase, Phase::Settling);
            assert_eq!(rig.engine.status.current_step_psi, target);
        }
        rig.pressure = target + 2.0;
        rig.until(Phase::Holding);
        assert_eq!(rig.engine.status.phase, Phase::Holding);
        let reference = rig.engine.hold_reference.unwrap();
        assert!((reference - (target + 2.0)).abs() < 0.1);
        for index in 0..49 {
            rig.pressure = target + 2.0 + if index % 2 == 0 { 0.1 } else { -0.1 };
            rig.tick();
            assert_eq!(rig.engine.status.phase, Phase::Holding);
            assert_eq!(rig.valves, CLOSED);
            assert_eq!(rig.engine.status.current_step_psi, target);
            assert!(!rig.engine.status.nitrogen_passed);
        }
        rig.tick();
        if target < 120.0 {
            assert_eq!(rig.engine.status.phase, Phase::NitrogenSetup);
            assert_eq!(rig.valves, CLOSED);
            rig.until(Phase::Raising);
            assert_eq!(rig.engine.status.phase, Phase::Raising);
        }
    }
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    rig.until(Phase::Paused);
    rig.dump();
    rig.pressure = 0.0;
    rig.until(Phase::Passed);
    assert!(rig.engine.status.nitrogen_passed);
}

#[test]
fn nitrogen_pt_continuing_leak_after_overshoot_never_advances() {
    let mut rig = Rig::new();
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    rig.until(Phase::Raising);
    rig.pressure = 54.0;
    rig.tick();
    rig.pressure = 52.0;
    rig.until(Phase::Holding);
    for index in 1..=50 {
        rig.pressure = 52.0 - index as f32 * 0.15;
        rig.tick();
        assert_eq!(rig.engine.status.current_step_psi, 50.0);
        if matches!(rig.engine.status.phase, Phase::PauseSetup | Phase::Paused) {
            break;
        }
    }
    rig.until(Phase::Paused);
    assert_eq!(rig.valves, CLOSED);
    rig.dump();
    rig.pressure = 0.0;
    rig.until(Phase::Cancelled);
    assert_eq!(rig.engine.status.phase, Phase::Cancelled);
    assert!(!rig.engine.status.nitrogen_passed);
    assert_eq!(rig.valves, RELIEVED);
}

#[test]
fn configured_pressure_steps_are_used_and_final_step_is_capped() {
    let mut rig = Rig::new();
    rig.engine.config.pressure_step_psi = 40.0;
    rig.engine.config.nitrogen_target_psi = 90.0;
    rig.baseline();
    for target in [40.0, 80.0, 90.0] {
        rig.until(Phase::Raising);
        assert_eq!(rig.engine.status.current_step_psi, target);
        rig.pressure = 5.0 + target;
        rig.until(Phase::Holding);
        for _ in 0..50 {
            rig.tick();
        }
    }
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert_eq!(rig.engine.test_hold(), Some(&TestHold::Passed));
}
#[test]
fn pressure_step_must_be_finite_and_positive() {
    for step in [0.0, -1.0, f32::INFINITY, f32::NAN] {
        let mut cfg = Rig::new().engine.config;
        cfg.pressure_step_psi = step;
        assert!(cfg.validate_settings().is_err());
        assert!(cfg.validate().is_err());
    }
    let cfg: Config = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg.pressure_step_psi, 50.0);
}
#[test]
fn leak_beyond_noise_fails_and_closes_supplies() {
    let mut rig = Rig::new();
    rig.baseline();
    rig.until(Phase::Raising);
    rig.pressure = 55.0;
    rig.until(Phase::Holding);
    rig.pressure = 45.0;
    rig.until(Phase::Paused);
    assert_eq!(rig.valves, CLOSED);
    rig.dump();
    rig.pressure = 5.0;
    rig.until(Phase::Cancelled);
    assert_eq!(rig.valves, RELIEVED);
    assert!(!rig.engine.active());
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    assert_eq!(rig.engine.status.phase, Phase::BaselineSetup);
    assert!(!rig.engine.status.nitrogen_passed);
}
#[test]
fn noise_only_does_not_fail_hold() {
    let mut rig = Rig::new();
    rig.baseline();
    rig.until(Phase::Raising);
    rig.pressure = 55.0;
    rig.until(Phase::Holding);
    for i in 0..50 {
        rig.pressure = if i % 2 == 0 { 53.0 } else { 57.0 };
        rig.tick();
        assert_ne!(rig.engine.status.phase, Phase::Fault);
    }
}
#[test]
fn stale_pressure_pauses_closed_instead_of_reporting_pass() {
    let mut rig = Rig::new();
    rig.baseline();
    rig.until(Phase::Raising);
    let mut input = rig.input();
    input.pressure.as_mut().unwrap().at_ms = 0;
    let effects = rig.engine.tick(input);
    assert_eq!(effects.valves, vec![(3, false), (4, false)]);
    assert!(
        effects
            .notification
            .as_deref()
            .unwrap()
            .starts_with("Sequence paused: Tank pressure")
    );
    rig.effects(effects);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert_eq!(rig.valves, CLOSED);
    assert!(!rig.engine.status.nitrogen_passed);
}
#[test]
fn missing_valve_ack_never_opens_supply() {
    let mut rig = Rig::new();
    rig.request(Action::NitrogenTest);
    let mut input = rig.input();
    input.now_ms += 5100;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    input.valves = [None; 5];
    let effects = rig.engine.tick(input);
    assert!(!effects.valves.iter().any(|(_, open)| *open));
    rig.effects(effects);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert!(rig.engine.failure().is_some());
    assert!(!rig.valves[3] && !rig.valves[4]);
}
#[test]
fn valve_timeout_identifies_missing_stale_and_wrong_reports() {
    let mut rig = Rig::new();
    rig.now = 100;
    rig.request(Action::SelfTest);
    let mut input = rig.input();
    input.now_ms += 5100;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    input.valves[0] = None;
    input.valves[1] = Some(ValveState {
        open: true,
        at_ms: 0,
    });
    input.valves[2] = Some(ValveState {
        open: false,
        at_ms: input.now_ms,
    });
    input.valves[3] = Some(ValveState {
        open: false,
        at_ms: input.now_ms,
    });
    input.valves[4] = Some(ValveState {
        open: false,
        at_ms: input.now_ms,
    });
    let effects = rig.engine.tick(input);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert!(!effects.valves.iter().any(|(_, open)| *open));
    let message = effects.notification.unwrap();
    assert!(message.starts_with("Sequence paused: Valve acknowledgement timed out"));
    assert!(message.ends_with("Review and Resume or Cancel."));
    assert!(message.contains("Pilot closed: no report"));
    assert!(message.contains("Vent open: no fresh report"));
    assert!(message.contains("Dump open: opposite state reported"));
    assert!(!message.contains("Nitrogen closed:"));
}
#[test]
fn self_test_uses_recent_resting_reports_and_only_confirms_changed_valves() {
    let mut rig = Rig::new();
    let mut input = rig.input();
    let effects = rig.engine.request(Action::SelfTest, input).unwrap();
    // The normal vent/dump-open state requires no initial movement.
    assert!(effects.valves.is_empty());
    let mut commands = Vec::new();
    for _ in 0..300 {
        input.now_ms += 100;
        input.pressure.as_mut().unwrap().at_ms = input.now_ms;
        // Boards publish full physical snapshots every second, even if no valve changed.
        if input.now_ms.is_multiple_of(1000) {
            for state in input.valves.iter_mut().flatten() {
                state.at_ms = input.now_ms;
            }
        }
        let effects = rig.engine.tick(input);
        assert_ne!(rig.engine.status.phase, Phase::Fault);
        assert!(effects.valves.len() <= 1);
        for (i, open) in effects.valves {
            commands.push((i, open));
            // A command also produces its own fresh physical reply.
            input.valves[i] = Some(ValveState {
                open,
                at_ms: input.now_ms,
            });
        }
        if rig.engine.status.phase == Phase::Idle {
            break;
        }
    }
    assert_eq!(rig.engine.status.phase, Phase::Idle);
    assert_eq!(
        commands,
        vec![
            (0, true),
            (0, false),
            (1, false),
            (1, true),
            (2, false),
            (2, true),
            (3, true),
            (3, false),
            (4, true),
            (4, false)
        ]
    );
}
#[test]
fn self_test_waits_for_each_unknown_resting_state_and_pauses_without_reply() {
    let mut rig = Rig::new();
    let mut input = rig.input();
    input.valves = [None; 5];
    let effects = rig.engine.request(Action::SelfTest, input).unwrap();
    assert_eq!(effects.valves, vec![(3, false)]);
    input.now_ms += 100;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    assert!(rig.engine.tick(input).valves.is_empty());
    input.valves[3] = Some(ValveState {
        open: false,
        at_ms: input.now_ms,
    });
    assert_eq!(rig.engine.tick(input).valves, vec![(4, false)]);
    input.now_ms += 5100;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    let effects = rig.engine.tick(input);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert!(!effects.valves.iter().any(|(_, open)| *open));
    assert!(
        effects
            .notification
            .unwrap()
            .contains("Nitrous closed: no report")
    );
    assert!(effects.valves.contains(&(3, false)));
    assert!(effects.valves.contains(&(4, false)));
}
#[test]
fn self_test_gives_each_dispatched_valve_its_own_five_seconds() {
    let mut rig = Rig::new();
    let mut input = rig.input();
    input.valves = [None; 5];
    assert_eq!(
        rig.engine.request(Action::SelfTest, input).unwrap().valves,
        vec![(3, false)]
    );
    input.now_ms += 4000;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    input.valves[3] = Some(ValveState {
        open: false,
        at_ms: input.now_ms,
    });
    assert_eq!(rig.engine.tick(input).valves, vec![(4, false)]);
    input.now_ms += 4999;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    input.valves[3].as_mut().unwrap().at_ms = input.now_ms;
    assert!(rig.engine.tick(input).valves.is_empty());
    assert_ne!(rig.engine.status.phase, Phase::Fault);
    input.now_ms += 1;
    input.pressure.as_mut().unwrap().at_ms = input.now_ms;
    let effects = rig.engine.tick(input);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert!(!effects.valves.iter().any(|(_, open)| *open));
}
#[test]
fn every_automatic_valve_phase_uses_the_same_ack_deadline() {
    for phase in [
        Phase::BaselineSetup,
        Phase::NitrogenSetup,
        Phase::FillSetup,
        Phase::Raising,
        Phase::Settling,
        Phase::Holding,
        Phase::Dumping,
        Phase::Filling,
        Phase::PauseSetup,
        Phase::CancelSetup,
        Phase::Paused,
    ] {
        let mut rig = Rig::new();
        let mut input = rig.input();
        rig.engine.configure(phase, CLOSED, input.now_ms, "test");
        input.valves = [None; 5];
        input.now_ms += 4999;
        assert!(!rig.engine.valve_ack_expired(input), "{phase:?}");
        input.now_ms += 1;
        assert!(rig.engine.valve_ack_expired(input), "{phase:?}");
    }
}
#[test]
fn self_test_exercises_one_valve_at_a_time_and_restores_normally_open_valves() {
    let mut rig = Rig::new();
    rig.request(Action::SelfTest);
    rig.until(Phase::SelfHold);
    let mut seen = Vec::new();
    for _ in 0..300 {
        if rig.engine.status.phase == Phase::SelfHold {
            assert_eq!(
                rig.valves
                    .iter()
                    .zip(RELIEVED)
                    .filter(|(v, normal)| **v != *normal)
                    .count(),
                1
            );
            let valve = rig
                .valves
                .iter()
                .zip(RELIEVED)
                .position(|(v, normal)| *v != normal)
                .unwrap();
            if !seen.contains(&valve) {
                seen.push(valve);
            }
        }
        rig.tick();
        if rig.engine.status.phase == Phase::Idle {
            break;
        }
    }
    assert_eq!(seen, vec![0, 1, 2, 3, 4]);
    assert_eq!(rig.valves, RELIEVED);
    assert_eq!(rig.engine.status.phase, Phase::Idle);
}
#[test]
fn explicit_nitrogen_steps_survive_serialization_and_use_each_wait() {
    let mut rig = Rig::new();
    rig.engine.config.pressure_ceiling_psi = Some(700.0);
    rig.engine.config.nitrogen_steps = vec![
        NitrogenStep {
            target_psi: 100.0,
            settle_ms: 3000,
            hold_ms: 1000,
        },
        NitrogenStep {
            target_psi: 300.0,
            settle_ms: 1000,
            hold_ms: 2000,
        },
        NitrogenStep {
            target_psi: 500.0,
            settle_ms: 2000,
            hold_ms: 3000,
        },
    ];
    let json = serde_json::to_string(&rig.engine.config).unwrap();
    assert_eq!(
        serde_json::from_str::<Config>(&json).unwrap(),
        rig.engine.config
    );
    assert_eq!(rig.engine.config.nitrogen_target_psi(), 500.0);
    rig.pressure = 0.0;
    rig.request(Action::NitrogenTest);
    for step in rig.engine.config.nitrogen_steps.clone() {
        rig.until(Phase::Raising);
        assert_eq!(rig.engine.status.current_step_psi, step.target_psi);
        rig.pressure = step.target_psi;
        rig.until(Phase::Settling);
        let settled_at = rig.engine.phase_since;
        rig.until(Phase::Holding);
        assert!(rig.now - settled_at >= step.settle_ms);
        let held_at = rig.now;
        while rig.engine.status.phase == Phase::Holding {
            rig.tick();
        }
        assert!(rig.now - held_at >= step.hold_ms);
        assert_ne!(rig.engine.status.phase, Phase::Fault);
    }
    rig.until(Phase::Paused);
    rig.dump();
    rig.pressure = 0.0;
    rig.until(Phase::Passed);
    assert!(rig.engine.status.nitrogen_passed);
}
#[test]
fn explicit_steps_and_fill_settings_reject_unsafe_bounds() {
    let mut config = Config::default();
    let good = NitrogenStep {
        target_psi: 100.0,
        settle_ms: 1000,
        hold_ms: 1000,
    };
    for bad in [
        NitrogenStep {
            target_psi: f32::NAN,
            ..good.clone()
        },
        NitrogenStep {
            settle_ms: 0,
            ..good.clone()
        },
        NitrogenStep {
            hold_ms: 600001,
            ..good.clone()
        },
    ] {
        config.nitrogen_steps = vec![bad];
        assert!(config.validate_settings().is_err());
    }
    config.nitrogen_steps = vec![good.clone(), good];
    assert!(config.validate_settings().is_err());
    config.nitrogen_steps = (1..=33)
        .map(|i| NitrogenStep {
            target_psi: i as f32,
            settle_ms: 1000,
            hold_ms: 1000,
        })
        .collect();
    assert!(config.validate_settings().is_err());
    config.nitrogen_steps = (1..=4)
        .map(|i| NitrogenStep {
            target_psi: i as f32,
            settle_ms: 600000,
            hold_ms: 600000,
        })
        .collect();
    assert!(config.validate_settings().is_err());
    config.nitrogen_steps.clear();
    config.fill_overfill_kg = 0.101;
    assert!(config.validate_settings().is_err());
    config.fill_overfill_kg = 0.1;
    config.fill_tolerance_kg = 0.071;
    assert!(config.validate_settings().is_err());
    config.fill_tolerance_kg = 0.07;
    config.fill_settle_ms = 999;
    assert!(config.validate_settings().is_err());
}
#[test]
fn ordinary_targets_wait_for_board_acks_and_settle_after_last_ack() {
    let mut rig = Rig::new();
    rig.engine.status.phase = Phase::Raising;
    let mut effects = rig
        .engine
        .configure(Phase::Settling, CLOSED, rig.now, "settle");
    for index in [3, 4, 0, 1, 2] {
        assert_eq!(effects.valves, vec![(index, false)]);
        // Old cached CLOSED feedback cannot release the next command.
        let mut stale = rig.input();
        stale.valves[index].as_mut().unwrap().at_ms =
            rig.engine.self_ack_since[index].saturating_sub(1);
        assert!(rig.engine.tick(stale).valves.is_empty());
        rig.effects(effects);
        rig.now += 1000;
        effects = rig.engine.tick(rig.input());
    }
    assert_eq!(rig.engine.status.phase, Phase::Settling);
    assert_eq!(rig.engine.phase_since, rig.now);
    assert!(effects.valves.is_empty());
}
#[test]
fn manual_override_cancels_automation_without_clearing_safety_or_test_evidence() {
    let mut rig = Rig::new();
    rig.engine.status.nitrogen_passed = true;
    rig.engine.status.self_test_locked = true;
    rig.engine.nitrous_session = true;
    let _ = rig
        .engine
        .configure(Phase::FillSetup, FILL_READY, rig.now, "fill");
    rig.engine.manual_override();
    assert!(
        rig.engine.status.nitrogen_passed
            && rig.engine.status.self_test_locked
            && rig.engine.nitrous_session()
    );
    for _ in 0..100 {
        rig.now += 100;
        assert!(rig.engine.tick(rig.input()).valves.is_empty());
    }
    rig.engine.fault(rig.now, "latched");
    rig.engine.manual_override();
    assert_eq!(rig.engine.status.phase, Phase::Fault);
}
#[test]
fn previously_acked_but_now_stale_board_reports_cannot_sustain_automation() {
    let mut rig = Rig::new();
    rig.engine.status.phase = Phase::Holding;
    rig.engine.target = CLOSED;
    rig.engine.self_ack_since = [100; 5];
    rig.now = 10000;
    let mut input = rig.input();
    input.valves = input.valves.map(|v| {
        v.map(|mut v| {
            v.open = false;
            v.at_ms = 10000 - VALVE_REPORT_FRESH_MS - 1;
            v
        })
    });
    let effects = rig.engine.tick(input);
    assert_eq!(rig.engine.status.phase, Phase::PauseSetup);
    assert_eq!(effects.valves, vec![(3, false), (4, false)]);
    let message = effects.notification.unwrap();
    assert!(message.starts_with("Sequence paused:"));
    assert!(message.contains("no fresh report"));
}
#[test]
fn progress_getter_preserves_actual_sequence_outputs_and_transitions() {
    for action in [Action::SelfTest, Action::NitrogenTest] {
        let mut control = Rig::new();
        let mut observed = Rig::new();
        control.request(action);
        observed.request(action);
        let mut finished = false;
        for _ in 0..1000 {
            let pressure = match control.engine.status.phase {
                Phase::Raising | Phase::Settling | Phase::Holding => {
                    control
                        .engine
                        .status
                        .baseline
                        .as_ref()
                        .map_or(5., |b| b.average_psi)
                        + control.engine.status.current_step_psi
                }
                _ => 5.,
            };
            control.pressure = pressure;
            observed.pressure = pressure;
            for _ in 0..3 {
                let view = observed.engine.progress_observation(observed.input());
                assert_eq!(view.phase, observed.engine.status.phase);
                assert_eq!(
                    view.all_valves_confirmed_by_engine,
                    observed.engine.confirmed(observed.input())
                );
                assert_eq!(
                    view.fresh_pressure_psi,
                    Engine::fresh_pressure(observed.input())
                );
            }
            if control.engine.status.phase == Phase::Paused && control.engine.test_hold().is_some()
            {
                control.dump();
                observed.dump();
            }
            control.now += 100;
            observed.now += 100;
            let expected = control.engine.tick(control.input());
            let actual = observed.engine.tick(observed.input());
            assert_eq!(expected.valves, actual.valves);
            assert_eq!(expected.notification, actual.notification);
            control.effects(expected);
            observed.effects(actual);
            assert_eq!(
                serde_json::to_value(&control.engine.status).unwrap(),
                serde_json::to_value(&observed.engine.status).unwrap()
            );
            assert_eq!(control.engine.phase_since, observed.engine.phase_since);
            assert_eq!(control.engine.command_since, observed.engine.command_since);
            assert_eq!(control.engine.samples.len(), observed.engine.samples.len());
            assert_eq!(control.engine.self_index, observed.engine.self_index);
            assert_eq!(
                control.engine.nitrogen_step_index,
                observed.engine.nitrogen_step_index
            );
            if matches!(action, Action::SelfTest) && control.engine.status.phase == Phase::Idle
                || matches!(action, Action::NitrogenTest)
                    && control.engine.status.phase == Phase::Passed
            {
                finished = true;
                break;
            }
            assert_ne!(control.engine.status.phase, Phase::Fault);
        }
        assert!(
            finished,
            "Actual {action:?} sequence did not reach its actual engine terminal phase: {:?}",
            control.engine.status
        );
    }
}
#[test]
fn progress_getter_keeps_missing_stale_future_and_nonfinite_inputs_unknown() {
    let engine = Engine::default();
    let mut input = Inputs {
        now_ms: 3000,
        pressure: None,
        valves: [None; 5],
        interlock: true,
        prelaunch: true,
    };
    let view = engine.progress_observation(input);
    assert!(view.fresh_pressure_psi.is_none());
    assert!(view.valves.iter().all(|v| v.fresh_readback_open.is_none()));
    input.pressure = Some(Sample {
        value: f32::NAN,
        at_ms: 3000,
    });
    input.valves[0] = Some(ValveState {
        open: true,
        at_ms: 999,
    });
    let view = engine.progress_observation(input);
    assert!(view.fresh_pressure_psi.is_none());
    assert_eq!(view.valves[0].raw_readback_open, Some(true));
    assert_eq!(view.valves[0].fresh_readback_open, None);
    input.pressure = Some(Sample {
        value: 0.,
        at_ms: 3001,
    });
    input.valves[0] = Some(ValveState {
        open: true,
        at_ms: 3001,
    });
    let view = engine.progress_observation(input);
    assert!(view.fresh_pressure_psi.is_none());
    assert_eq!(view.valves[0].readback_age_ms, None);
    assert_eq!(view.valves[0].fresh_readback_open, None);
    input.pressure = Some(Sample {
        value: 0.,
        at_ms: 1000,
    });
    input.valves[0] = Some(ValveState {
        open: false,
        at_ms: 1000,
    });
    let view = engine.progress_observation(input);
    assert_eq!(view.fresh_pressure_psi, Some(0.));
    assert_eq!(view.valves[0].fresh_readback_open, Some(false));
}
