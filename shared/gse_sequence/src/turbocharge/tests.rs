use super::*;
use crate::ValveState;
fn config() -> Config {
    Config {
        pressure_ceiling_psi: Some(900.0),
        turbocharge_max_added_mass_kg: Some(0.3),
        fill_settle_ms: 1000,
        // These fixtures use 1 and 10 kg targets.
        launch_mass_min_kg: 0.5,
        launch_mass_max_kg: 20.0,
        ..Config::default()
    }
}
fn context() -> Context {
    Context {
        reset_generation: 1,
        qualification_generation: 2,
        configuration: [3; 32],
    }
}
#[test]
fn progress_getter_reads_actual_targets_without_advancing_controller() {
    let rig = Rig::new(1.0);
    let before = (
        rig.c.phase,
        rig.c.desired,
        rig.c.pending,
        rig.c.waiting,
        rig.c.command_since,
        rig.c.since,
        rig.c.count,
        rig.c.sum.to_bits(),
    );
    for _ in 0..5 {
        let view = rig.c.progress_observation();
        assert_eq!(view.phase, rig.c.phase);
        assert_eq!(view.desired, rig.c.desired);
        assert_eq!(
            view.pressure_target_psi.to_bits(),
            rig.c.pressure_target.to_bits()
        );
        assert_eq!(
            view.liquid_target_mass_kg.to_bits(),
            rig.c.target_mass.to_bits()
        );
    }
    assert_eq!(
        before,
        (
            rig.c.phase,
            rig.c.desired,
            rig.c.pending,
            rig.c.waiting,
            rig.c.command_since,
            rig.c.since,
            rig.c.count,
            rig.c.sum.to_bits()
        )
    );
}
#[test]
fn pressure_deadband_boundaries_settle_closed_and_never_restart() {
    for band in [8.0_f32, 12.0, 16.0] {
        for pressure in [
            745.0,
            745.0 - band,
            (745.0 - band).next_up(),
            745.0 - band / 2.0,
        ] {
            let mut r = Rig::new(10.0);
            r.c.pressure_deadband = band;
            r.pressure = pressure;
            for _ in 0..60 {
                r.step();
                if r.evidence.is_some() {
                    break;
                }
            }
            let evidence = r.evidence.as_ref().expect("in-band closed tank settles");
            assert!(evidence.valid());
            assert_eq!(evidence.pressure_deadband_psi, band);
            assert!(!r.events.contains(&(3, true)));
            let count = r.events.len();
            r.pressure = 100.0;
            for _ in 0..10 {
                r.step();
            }
            assert_eq!(r.c.phase(), Phase::Complete);
            assert_eq!(r.events.len(), count, "completed controller never restarts");
        }
        let mut below = Rig::new(10.0);
        below.c.pressure_deadband = band;
        below.pressure = (745.0 - band).next_down();
        below.reach_raising();
        assert!(below.events.contains(&(3, true)));
        // Hysteresis does not move the nitrogen shutoff point below target.
        below.pressure = 744.875;
        assert!(below.step().effects.valves.is_empty());
        assert_eq!(below.c.phase(), Phase::Raising);
        below.pressure = 745.0;
        assert_eq!(below.step().effects.valves, vec![(3, false)]);
        while below.c.phase() != Phase::Settling {
            below.step();
        }
        for index in 0..40 {
            below.pressure = if index % 2 == 0 { 745.0 - band } else { 745.0 };
            let update = below.step();
            assert!(update.cancelled.is_none());
            if below.evidence.is_some() {
                break;
            }
        }
        assert!(below.evidence.as_ref().is_some_and(Evidence::valid));
        let mut low = Rig::new(10.0);
        low.c.pressure_deadband = band;
        low.pressure = 745.0;
        while low.c.phase() != Phase::Settling {
            low.step();
        }
        low.pressure = (745.0 - band).next_down();
        assert!(low.step().cancelled.is_some());
        assert_eq!(low.c.phase(), Phase::Cancelled);
        assert!(low.c.desired.iter().all(|open| !open));
    }
}

#[test]
fn deadband_defaults_validate_and_cannot_make_zero_pressure_ready() {
    let old: Config = serde_json::from_str("{}").unwrap();
    assert_eq!(old.turbocharge_pressure_deadband_psi, 12.0);
    for band in [f32::NAN, f32::INFINITY, 0.0, 7.99, 16.01] {
        let mut cfg = config();
        cfg.turbocharge_pressure_deadband_psi = band;
        assert!(cfg.validate_settings().is_err());
        let r = Rig::new(10.0);
        assert!(
            Controller::start(
                &cfg,
                10.,
                745.,
                r.input(),
                Some(Sample {
                    value: 10.,
                    at_ms: r.now,
                }),
                context()
            )
            .is_err()
        );
    }
    for band in [8., 12., 16.] {
        let mut cfg = config();
        cfg.turbocharge_pressure_deadband_psi = band;
        let r = Rig::new(10.0);
        assert!(
            Controller::start(
                &cfg,
                10.,
                band,
                r.input(),
                Some(Sample {
                    value: 10.,
                    at_ms: r.now,
                }),
                context()
            )
            .is_err()
        );
    }
}

#[test]
fn outstanding_command_requires_strictly_newer_observation() {
    let mut rig = Rig::new(1.0);
    let i = rig.c.waiting.unwrap();
    rig.valves[i] = Some(ValveState {
        open: rig.c.desired[i],
        at_ms: rig.now,
    });
    let old = rig.c.tick(
        rig.input(),
        Some(Sample {
            value: rig.mass,
            at_ms: rig.now,
        }),
        context(),
    );
    assert!(old.effects.valves.is_empty());
    assert_eq!(rig.c.waiting, Some(i));
    rig.now += 1;
    rig.valves[i].as_mut().unwrap().at_ms = rig.now;
    let fresh = rig.c.tick(
        rig.input(),
        Some(Sample {
            value: rig.mass,
            at_ms: rig.now,
        }),
        context(),
    );
    assert_eq!(fresh.effects.valves.len(), 1);
    assert_ne!(rig.c.waiting, Some(i));
}
struct Rig {
    c: Controller,
    now: u64,
    mass: f32,
    pressure: f32,
    valves: [Option<ValveState>; 5],
    events: Vec<(usize, bool)>,
    evidence: Option<Evidence>,
}
impl Rig {
    fn new(target: f32) -> Self {
        Self::with_config(target, &config())
    }
    fn with_config(target: f32, config: &Config) -> Self {
        let input = Inputs {
            now_ms: 100,
            pressure: Some(Sample {
                value: 100.0,
                at_ms: 100,
            }),
            valves: [None; 5],
            interlock: true,
            prelaunch: true,
        };
        let (c, e) = Controller::start(
            config,
            target,
            745.0,
            input,
            Some(Sample {
                value: target,
                at_ms: 100,
            }),
            context(),
        )
        .unwrap();
        let mut r = Self {
            c,
            now: 100,
            mass: target,
            pressure: 100.0,
            valves: [None; 5],
            events: vec![],
            evidence: None,
        };
        r.apply(e);
        r
    }
    fn apply(&mut self, e: Effects) {
        for (i, open) in e.valves {
            assert_ne!((i, open), (4, true), "Turbocharge never admits nitrous");
            self.events.push((i, open));
            self.valves[i] = Some(ValveState {
                open,
                at_ms: self.now + 1,
            });
        }
    }
    fn input(&self) -> Inputs {
        Inputs {
            now_ms: self.now,
            pressure: Some(Sample {
                value: self.pressure,
                at_ms: self.now,
            }),
            valves: self.valves,
            interlock: true,
            prelaunch: true,
        }
    }
    fn step(&mut self) -> Update {
        self.now += 100;
        for state in self.valves.iter_mut().flatten() {
            state.at_ms = self.now;
        } // explicit fresh inert physical reports
        let u = self.c.tick(
            self.input(),
            Some(Sample {
                value: self.mass,
                at_ms: self.now,
            }),
            context(),
        );
        self.apply(Effects {
            valves: u.effects.valves.clone(),
            notification: None,
        });
        if let Some(e) = &u.completed {
            self.evidence = Some(e.clone());
        }
        u
    }
    fn reach_raising(&mut self) {
        for _ in 0..10 {
            self.step();
            if self.c.phase() == Phase::Raising {
                return;
            }
        }
        panic!("raising not reached");
    }
}
#[test]
fn closes_every_valve_before_n2_and_records_bounded_added_mass_outside_old_band() {
    let mut r = Rig::new(10.0);
    assert_eq!(r.events, vec![(3, false)]);
    r.reach_raising();
    assert_eq!(
        &r.events[..6],
        &[
            (3, false),
            (4, false),
            (0, false),
            (1, false),
            (2, false),
            (3, true)
        ]
    );
    r.mass = 10.2;
    r.pressure = 745.0;
    r.step();
    assert!(r.events.contains(&(3, false)));
    for _ in 0..20 {
        r.step();
        if r.evidence.is_some() {
            break;
        }
    }
    let e = r.evidence.unwrap();
    assert_eq!(e.nitrous_target_mass_kg, 10.0);
    assert!((e.added_mass_kg - 0.2).abs() < 0.0001);
    assert!((e.after_mass.value - e.nitrous_target_mass_kg).abs() > config().fill_tolerance_kg);
    assert!(e.accepts_mass(
        context(),
        Sample {
            value: 10.2,
            at_ms: r.now
        },
        r.now,
        config().fill_tolerance_kg
    ));
    assert!(!e.accepts_mass(
        context(),
        Sample {
            value: 10.31,
            at_ms: r.now
        },
        r.now,
        config().fill_tolerance_kg
    ));
    assert!(r.valves.iter().all(|v| v.is_some_and(|v| !v.open)));
    let json = serde_json::to_string(&e).unwrap();
    let restored: Evidence = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.context, e.context);
}
#[test]
fn unset_limits_invalid_targets_and_unqualified_inventory_refuse_start() {
    let r = Rig::new(10.0);
    let i = r.input();
    let m = Some(Sample {
        value: 10.0,
        at_ms: r.now,
    });
    let mut c = config();
    c.turbocharge_max_added_mass_kg = None;
    assert!(Controller::start(&c, 10.0, 745.0, i, m, context()).is_err());
    c = config();
    c.pressure_ceiling_psi = None;
    assert!(Controller::start(&c, 10.0, 745.0, i, m, context()).is_err());
    assert!(Controller::start(&config(), 10.0, 900.0, i, m, context()).is_err());
    assert!(
        Controller::start(
            &config(),
            10.0,
            745.0,
            i,
            Some(Sample {
                value: 0.4,
                at_ms: r.now
            }),
            context()
        )
        .is_err()
    );
}
#[test]
fn initial_inventory_uses_the_absolute_launch_mass_window() {
    let i = Rig::new(8.0).input();
    let start = |target: f32, mass: f32| {
        let config = Config {
            launch_mass_min_kg: 4.0,
            launch_mass_max_kg: 9.0,
            ..config()
        };
        let mass = Some(Sample {
            value: mass,
            at_ms: i.now_ms,
        });
        Controller::start(&config, target, 745.0, i, mass, context()).map(|_| ())
    };
    for sign in [1.0, -1.0] {
        for mass in [4.0, 5.08, 7.0, 9.0] {
            start(8.0 * sign, mass * sign).unwrap();
        }
        for mass in [3.99, 9.01, -8.0, f32::NAN] {
            assert!(start(8.0 * sign, mass * sign).is_err(), "{mass}");
        }
    }
    assert_eq!(
        start(8.0, 3.99).unwrap_err(),
        "Nitrous mass must be 4 to 9 kg before Turbocharge"
    );
}
#[test]
fn reset_or_launch_never_emits_cancel_outputs_from_old_controller() {
    for reset in [true, false] {
        let mut r = Rig::new(10.0);
        let mut i = r.input();
        let mut ctx = context();
        if reset {
            ctx.reset_generation += 1;
        } else {
            i.prelaunch = false;
        }
        let u = r.c.tick(
            i,
            Some(Sample {
                value: 10.0,
                at_ms: r.now,
            }),
            ctx,
        );
        assert!(u.cancelled.is_some() && u.effects.valves.is_empty());
    }
}
#[test]
fn missing_stale_mass_pressure_interlock_and_overfill_pause_without_abort() {
    for case in 0..6 {
        let mut r = Rig::new(10.0);
        r.reach_raising();
        let mut i = r.input();
        let mut m = Some(Sample {
            value: r.mass,
            at_ms: r.now,
        });
        match case {
            0 => m = None,
            1 => {
                i.now_ms += 2001;
            }
            2 => i.pressure = None,
            3 => i.interlock = false,
            4 => {
                m = Some(Sample {
                    value: 10.31,
                    at_ms: r.now,
                })
            }
            _ => {
                m = Some(Sample {
                    value: 9.8,
                    at_ms: r.now,
                })
            }
        }
        let u = r.c.tick(i, m, context());
        assert!(u.cancelled.is_some());
        assert_eq!(u.effects.valves.len(), 5);
        assert!(u.effects.valves.iter().all(|(_, on)| !*on));
    }
}
#[test]
fn opposite_or_missing_ack_never_opens_nitrogen() {
    let mut r = Rig::new(10.0);
    r.now += 1;
    r.valves[3] = Some(ValveState {
        open: true,
        at_ms: r.now,
    });
    let u = r.c.tick(
        r.input(),
        Some(Sample {
            value: r.mass,
            at_ms: r.now,
        }),
        context(),
    );
    assert!(u.cancelled.is_some());
    assert!(!r.events.contains(&(3, true)));
    let mut r = Rig::new(10.0);
    r.now += VALVE_ACK_TIMEOUT_MS;
    r.valves = [None; 5];
    let u = r.c.tick(
        r.input(),
        Some(Sample {
            value: r.mass,
            at_ms: r.now,
        }),
        context(),
    );
    assert!(u.cancelled.is_some());
}
/// Firmware-sim run g1: Turbocharge cancelled right after its Nitrogen-open
/// command because the actuator board's periodic snapshot, captured after
/// the command left the station but before the board applied it, still
/// reported Nitrogen closed. That is a pending acknowledgement, not an
/// opposite report; only the acknowledgement deadline may cancel.
#[test]
fn pre_actuation_closed_snapshot_after_nitrogen_open_is_not_an_opposite_report() {
    let mut r = Rig::new(10.0);
    while r.c.phase() != Phase::OpeningNitrogen {
        r.step();
    }
    assert_eq!(r.events.last(), Some(&(3, true)));
    let commanded = r.c.command_since;
    // Undo the rig's instant actuation: the board has not applied it yet.
    for offset in [1, 40, 160, VALVE_ACK_TIMEOUT_MS - 1] {
        r.now = commanded + offset;
        for state in r.valves.iter_mut().flatten() {
            state.at_ms = r.now;
        }
        r.valves[3] = Some(ValveState {
            open: false,
            at_ms: r.now,
        });
        let u = r.c.tick(
            r.input(),
            Some(Sample {
                value: r.mass,
                at_ms: r.now,
            }),
            context(),
        );
        assert!(u.cancelled.is_none(), "cancelled at +{offset} ms: {u:?}");
        assert!(u.effects.valves.is_empty());
        assert_eq!(r.c.phase(), Phase::OpeningNitrogen);
    }
    // The real open report then advances normally.
    r.valves[3] = Some(ValveState {
        open: true,
        at_ms: r.now,
    });
    let u = r.c.tick(
        r.input(),
        Some(Sample {
            value: r.mass,
            at_ms: r.now,
        }),
        context(),
    );
    assert!(u.cancelled.is_none());
    assert_eq!(r.c.phase(), Phase::Raising);
}
#[test]
fn nitrogen_that_never_opens_still_cancels_at_the_ack_deadline() {
    let mut r = Rig::new(10.0);
    while r.c.phase() != Phase::OpeningNitrogen {
        r.step();
    }
    let commanded = r.c.command_since;
    r.now = commanded + VALVE_ACK_TIMEOUT_MS;
    for state in r.valves.iter_mut().flatten() {
        state.at_ms = r.now;
    }
    r.valves[3] = Some(ValveState {
        open: false,
        at_ms: r.now,
    });
    let u = r.c.tick(
        r.input(),
        Some(Sample {
            value: r.mass,
            at_ms: r.now,
        }),
        context(),
    );
    assert_eq!(
        u.cancelled.as_deref(),
        Some("Turbocharge valve reported the opposite state; pausing")
    );
    assert!(u.effects.valves.iter().all(|(_, open)| !*open));
}
#[test]
fn nitrogen_still_open_after_its_close_command_cancels_immediately() {
    let mut r = Rig::new(10.0);
    r.reach_raising();
    r.pressure = 745.0;
    let u = r.step();
    assert_eq!(u.effects.valves, vec![(3, false)]);
    assert_eq!(r.c.phase(), Phase::ClosingNitrogen);
    r.now += 1;
    r.valves[3] = Some(ValveState {
        open: true,
        at_ms: r.now,
    });
    let u = r.c.tick(
        r.input(),
        Some(Sample {
            value: r.mass,
            at_ms: r.now,
        }),
        context(),
    );
    assert!(u.cancelled.is_some());
    assert!(u.effects.valves.iter().all(|(_, open)| !*open));
}
#[test]
fn accepted_open_report_already_at_target_closes_n2_in_same_tick() {
    let mut r = Rig::new(10.0);
    while r.c.phase() != Phase::OpeningNitrogen {
        r.step();
    }
    r.pressure = 745.0;
    let u = r.step();
    assert_eq!(u.effects.valves, vec![(3, false)]);
}
#[test]
fn negative_calibrated_mass_direction_uses_bounded_added_inventory() {
    let mut r = Rig::new(-10.0);
    r.reach_raising();
    r.mass = -10.2;
    r.pressure = 745.0;
    for _ in 0..30 {
        r.step();
        if r.evidence.is_some() {
            break;
        }
    }
    let e = r.evidence.unwrap();
    assert!(e.added_mass_kg > 0.19 && e.added_mass_kg < 0.21);
}
#[test]
fn no_repeated_capture_can_manufacture_settled_evidence() {
    let mut r = Rig::new(10.0);
    r.reach_raising();
    r.pressure = 745.0;
    while r.c.phase() != Phase::Settling {
        r.step();
    }
    let capture = r.now;
    for _ in 0..30 {
        r.now += 100;
        for v in r.valves.iter_mut().flatten() {
            v.at_ms = r.now;
        }
        let u = r.c.tick(
            r.input(),
            Some(Sample {
                value: 10.0,
                at_ms: capture,
            }),
            context(),
        );
        assert!(u.completed.is_none());
    }
    assert_ne!(r.c.phase(), Phase::Complete);
}
#[test]
fn configured_custom_deadband_survives_public_start_close_and_settled_evidence() {
    for band in [8.0_f32, 9.5, 12.0, 16.0] {
        let mut cfg = config();
        cfg.turbocharge_pressure_deadband_psi = band;
        let mut r = Rig::with_config(8.0, &cfg);
        r.reach_raising();
        r.pressure = 745.0;
        assert_eq!(
            r.step().effects.valves,
            vec![(3, false)],
            "exact pressure target closes nitrogen"
        );
        r.pressure = 745.0 - band;
        for _ in 0..40 {
            let update = r.step();
            assert!(update.cancelled.is_none());
            if r.evidence.is_some() {
                break;
            }
        }
        let evidence = r.evidence.as_ref().expect("configured boundary settles");
        assert!(evidence.valid());
        assert_eq!(evidence.pressure_deadband_psi.to_bits(), band.to_bits());
        assert_eq!(evidence.after_pressure.value, 745.0 - band);
        assert!(r.valves.iter().all(|v| v.is_some_and(|v| !v.open)));
        assert_eq!(
            r.events.iter().filter(|&&(i, open)| i == 3 && open).count(),
            1
        );
    }
    for band in [8.0_f32.next_down(), 16.0_f32.next_up(), f32::NEG_INFINITY] {
        let mut cfg = config();
        cfg.turbocharge_pressure_deadband_psi = band;
        assert!(cfg.validate_settings().is_err());
        let r = Rig::new(8.0);
        assert!(
            Controller::start(
                &cfg,
                8.0,
                745.0,
                r.input(),
                Some(Sample {
                    value: 8.0,
                    at_ms: r.now
                }),
                context()
            )
            .is_err()
        );
    }
}
