use super::*;
use gse_sequence::{Action, Config, Engine, Inputs, RELIEVED, Sample, ValveState};
fn fixture() -> (Engine, Inputs, Cursor) {
    let mut engine = Engine::default();
    engine.config = Config {
        dry_self_test_confirmed: true,
        nitrogen_target_psi: 120.0, // Preserve this low-pressure test fixture.
        pressure_ceiling_psi: Some(200.),
        maximum_zero_offset_psi: Some(8.),
        ..Config::default()
    };
    let input = Inputs {
        now_ms: 100,
        pressure: Some(Sample {
            value: 5.,
            at_ms: 100,
        }),
        valves: RELIEVED.map(|open| Some(ValveState { open, at_ms: 100 })),
        interlock: true,
        prelaunch: true,
    };
    engine.request(Action::SelfTest, input).unwrap();
    let key = RunKey {
        backend_instance: "11".repeat(16),
        reset_epoch: "22".repeat(8),
        run_id: "33".repeat(16),
    };
    let cursor = Cursor::accepted(
        key,
        Kind::ValveSelfTest,
        None,
        engine.progress_observation(input),
        engine.progress_nitrogen_plan(),
    )
    .unwrap();
    (engine, input, cursor)
}
#[test]
fn idle_and_sticky_flags_never_create_a_pass_result() {
    let (engine, input, mut cursor) = fixture();
    let mut view = engine.progress_observation(input);
    view.phase = Phase::Idle;
    cursor.observe(view, Cause::Tick).unwrap();
    assert_eq!(cursor.snapshot().outcome, Outcome::Running);
    assert_eq!(
        cursor
            .seal(TerminalProof::EngineCompleted {
                kind: Kind::ValveSelfTest,
                before: view,
                after: view
            })
            .err(),
        Some(Error::Invalid)
    );
    assert!(!cursor.snapshot().cancel_allowed);
    assert!(
        cursor
            .snapshot()
            .steps
            .iter()
            .all(|step| step.state != StepState::Passed)
    );
    assert_eq!(
        cursor
            .seal(TerminalProof::DurablePass {
                kind: Kind::NitrogenTest,
                event_id: "wrong-producer-event".into()
            })
            .err(),
        Some(Error::Invalid)
    );
    cursor
        .seal(TerminalProof::DurablePass {
            kind: Kind::ValveSelfTest,
            event_id: "actual-persisted-event-fixture".into(),
        })
        .unwrap();
    assert_eq!(cursor.snapshot().outcome, Outcome::Passed);
}
#[test]
fn actual_self_test_tick_trace_accounts_for_every_planned_step() {
    let (mut engine, mut input, mut cursor) = fixture();
    let mut valves = RELIEVED;
    let mut completed = false;
    for _ in 0..1000 {
        input.now_ms += 100;
        input.pressure = Some(Sample {
            value: 5.,
            at_ms: input.now_ms,
        });
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        let before = engine.progress_observation(input);
        let effects = engine.tick(input);
        for (index, open) in effects.valves {
            valves[index] = open;
        }
        let after = engine.progress_observation(input);
        cursor.observe(after, Cause::Tick).unwrap();
        assert_ne!(after.phase, Phase::Fault);
        if before.phase == Phase::SelfFinish && after.phase == Phase::Idle {
            cursor
                .seal(TerminalProof::EngineCompleted {
                    kind: Kind::ValveSelfTest,
                    before,
                    after,
                })
                .unwrap();
            completed = true;
            break;
        }
    }
    assert!(completed);
    let unfinished = cursor
        .snapshot()
        .steps
        .iter()
        .filter(|s| s.state != StepState::Passed)
        .map(|s| (&s.id, s.state))
        .collect::<Vec<_>>();
    assert!(
        unfinished.is_empty(),
        "actual completed trace has unaccounted steps: {unfinished:?}"
    );
}
#[test]
fn maximum_actual_nitrogen_plan_preserves_all_step_outcomes_with_bounded_active_snapshot() {
    let (mut engine, mut input, _) = fixture();
    engine.manual_override();
    engine.config.nitrogen_steps = (1..=32)
        .map(|i| NitrogenStep {
            target_psi: i as f32 * 5.,
            settle_ms: 1000,
            hold_ms: 2000,
        })
        .collect();
    engine.request(Action::NitrogenTest, input).unwrap();
    let mut cursor = Cursor::accepted(
        RunKey {
            backend_instance: "1".repeat(32),
            reset_epoch: "2".repeat(16),
            run_id: "4".repeat(32),
        },
        Kind::NitrogenTest,
        None,
        engine.progress_observation(input),
        engine.progress_nitrogen_plan(),
    )
    .unwrap();
    let mut valves = RELIEVED;
    let mut completed = false;
    for _ in 0..3000 {
        input.now_ms += 100;
        let pressure = if matches!(
            engine.status.phase,
            Phase::Raising | Phase::Settling | Phase::Holding
        ) {
            engine
                .status
                .baseline
                .as_ref()
                .map_or(5., |b| b.average_psi)
                + engine.status.current_step_psi
        } else {
            5.
        };
        input.pressure = Some(Sample {
            value: pressure,
            at_ms: input.now_ms,
        });
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        let before = engine.progress_observation(input);
        // The operator's Dump choice at the passed top-step hold.
        let effects = if engine.status.phase == Phase::Paused && engine.test_hold().is_some() {
            engine.dump_test_hold(input).unwrap()
        } else {
            engine.tick(input)
        };
        for (i, open) in effects.valves {
            valves[i] = open;
        }
        let after = engine.progress_observation(input);
        assert_ne!(after.phase, Phase::Fault);
        cursor.observe(after, Cause::Tick).unwrap_or_else(|error| {
            panic!(
                "valid step {} phase {:?} reporting error {error:?}",
                after.nitrogen_step_index, after.phase
            )
        });
        assert!(
            serde_json::to_vec(cursor.snapshot()).unwrap().len()
                <= super::super::sequence_progress::MAX_ACTIVE_BYTES
        );
        if before.phase == Phase::Dumping && after.phase == Phase::Passed {
            cursor
                .seal(TerminalProof::EngineCompleted {
                    kind: Kind::NitrogenTest,
                    before,
                    after,
                })
                .unwrap();
            completed = true;
            break;
        }
    }
    assert!(completed);
    assert_eq!(cursor.snapshot().steps.len(), 131);
    assert!(cursor.snapshot().watch_history_truncated);
    assert!(
        cursor
            .snapshot()
            .steps
            .iter()
            .all(|s| s.state == StepState::Passed)
    );
}
#[test]
fn actual_turbo_controller_drives_real_steps_targets_and_pressurant_mass_without_early_pass() {
    use gse_sequence::turbocharge::{Context, Controller};
    let config = Config {
        pressure_ceiling_psi: Some(900.),
        turbocharge_max_added_mass_kg: Some(0.3),
        fill_settle_ms: 1000,
        launch_mass_min_kg: 0.5, // This fixture fills to 1 kg.
        ..Config::default()
    };
    let context = Context {
        reset_generation: 1,
        qualification_generation: 2,
        configuration: [3; 32],
    };
    let mut input = Inputs {
        now_ms: 100,
        pressure: Some(Sample {
            value: 100.,
            at_ms: 100,
        }),
        valves: gse_sequence::CLOSED.map(|open| Some(ValveState { open, at_ms: 100 })),
        interlock: true,
        prelaunch: true,
    };
    let mut mass = Sample {
        value: 1.,
        at_ms: 100,
    };
    let (mut controller, initial) =
        Controller::start(&config, 1., 200., input, Some(mass), context).unwrap();
    let mut engine = Engine::default();
    engine.status.phase = Phase::Turbocharge;
    let mut cursor = Cursor::accepted(
        RunKey {
            backend_instance: "1".repeat(32),
            reset_epoch: "2".repeat(16),
            run_id: "5".repeat(32),
        },
        Kind::Turbocharge,
        None,
        engine.progress_observation(input),
        &[],
    )
    .unwrap();
    cursor
        .observe_turbo(
            controller.progress_observation(),
            engine.progress_observation(input),
            Some(mass),
            input.now_ms,
            None,
        )
        .unwrap();
    let mut valves = gse_sequence::CLOSED;
    for (i, open) in initial.valves {
        valves[i] = open;
    }
    let mut saw_open = false;
    let mut done = false;
    for _ in 0..100 {
        input.now_ms += 100;
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        let pressure = if matches!(
            controller.phase(),
            TurboPhase::Raising | TurboPhase::ClosingNitrogen | TurboPhase::Settling
        ) {
            200.
        } else {
            100.
        };
        input.pressure = Some(Sample {
            value: pressure,
            at_ms: input.now_ms,
        });
        mass = Sample {
            value: if matches!(
                controller.phase(),
                TurboPhase::ClosingNitrogen | TurboPhase::Settling
            ) {
                1.1
            } else {
                1.
            },
            at_ms: input.now_ms,
        };
        let update = controller.tick(input, Some(mass), context);
        assert!(update.cancelled.is_none());
        for (i, open) in update.effects.valves {
            valves[i] = open;
        }
        cursor
            .observe_turbo(
                controller.progress_observation(),
                engine.progress_observation(input),
                Some(mass),
                input.now_ms,
                None,
            )
            .unwrap();
        if controller.phase() == TurboPhase::Raising {
            saw_open = true;
            assert!(
                !engine.progress_observation(input).valves[3].target_open,
                "engine proxy intentionally differs from real controller"
            );
            let step = cursor
                .snapshot()
                .steps
                .iter()
                .find(|s| Some(&s.id) == cursor.snapshot().current_step.as_ref())
                .unwrap();
            assert_eq!(
                step.watch
                    .iter()
                    .find(|w| w.id == "board-output-3")
                    .unwrap()
                    .target,
                Some(Value::Boolean(true))
            );
            assert_eq!(
                step.watch
                    .iter()
                    .find(|w| w.id == "tank-pressure")
                    .unwrap()
                    .target,
                Some(Value::Number(200.))
            );
            assert!(
                step.watch
                    .iter()
                    .find(|w| w.id == "combined-tank-mass")
                    .unwrap()
                    .target
                    .is_none(),
                "liquid inventory target is not a combined mass target"
            );
        }
        if update.completed.is_some() {
            done = true;
            break;
        }
    }
    assert!(saw_open && done);
    assert_eq!(
        cursor.snapshot().current_step.as_deref(),
        Some("turbo-record")
    );
    assert_eq!(
        cursor.snapshot().outcome,
        Outcome::Running,
        "controller completion alone is not durable inventory completion"
    );
    assert!(
        cursor.snapshot().steps[..5]
            .iter()
            .all(|s| s.state == StepState::Passed)
    );
    assert_eq!(cursor.snapshot().steps[5].state, StepState::Watching);
}
#[test]
fn actual_fill_and_trim_trace_tracks_real_pulse_and_waits_for_completion_hook() {
    use gse_sequence::{Baseline, fill_trim::Controller};
    let mut engine = Engine::default();
    engine.config = Config {
        nitrogen_target_psi: 120.0, // Preserve this low-pressure test fixture.
        pressure_ceiling_psi: Some(200.),
        maximum_zero_offset_psi: Some(8.),
        fill_settle_ms: 1000,
        ..Config::default()
    };
    engine.nitrous_target_psi = 100.;
    engine.status.phase = Phase::Passed;
    engine.status.nitrogen_passed = true;
    engine.status.baseline = Some(Baseline {
        average_psi: 5.,
        min_psi: 5.,
        max_psi: 5.,
        noise_psi: 0.,
        samples: 100,
    });
    let mut input = Inputs {
        now_ms: 100,
        pressure: Some(Sample {
            value: 5.,
            at_ms: 100,
        }),
        valves: RELIEVED.map(|open| Some(ValveState { open, at_ms: 100 })),
        interlock: true,
        prelaunch: true,
    };
    let initial = engine.request(Action::StartFill, input).unwrap();
    let mut valves = RELIEVED;
    for (i, open) in initial.valves {
        valves[i] = open;
    }
    let mut cursor = Cursor::accepted(
        RunKey {
            backend_instance: "1".repeat(32),
            reset_epoch: "2".repeat(16),
            run_id: "6".repeat(32),
        },
        Kind::Fill,
        None,
        engine.progress_observation(input),
        &[],
    )
    .unwrap();
    for _ in 0..20 {
        input.now_ms += 100;
        input.pressure = Some(Sample {
            value: 5.,
            at_ms: input.now_ms,
        });
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        let effects = engine.tick(input);
        for (i, open) in effects.valves {
            valves[i] = open;
        }
        cursor
            .observe(engine.progress_observation(input), Cause::Tick)
            .unwrap();
        if engine.status.phase == Phase::Filling {
            break;
        }
    }
    assert_eq!(engine.status.phase, Phase::Filling);
    let (mut controller, initial) =
        Controller::start(input.now_ms, 10., 200., &engine.config).unwrap();
    engine.manual_override();
    engine.status.phase = Phase::PauseSetup;
    let first_mass = Sample {
        value: 10.2,
        at_ms: input.now_ms,
    };
    cursor
        .observe_trim(
            controller.progress_observation(),
            engine.progress_observation(input),
            Some(first_mass),
            input.now_ms,
            None,
        )
        .unwrap();
    for (i, open) in initial.valves {
        valves[i] = open;
    }
    let mut pulsed = false;
    let mut complete = None;
    for _ in 0..200 {
        input.now_ms += 100;
        input.pressure = Some(Sample {
            value: 5.,
            at_ms: input.now_ms,
        });
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        if matches!(
            controller.phase(),
            TrimPhase::Venting | TrimPhase::VentClosing
        ) {
            pulsed = true;
        }
        let mass = Sample {
            value: if pulsed { 10. } else { 10.2 },
            at_ms: input.now_ms,
        };
        let update = controller.tick(input, Some(mass));
        assert!(update.fault.is_none(), "{:?}", update.fault);
        for (i, open) in update.effects.valves {
            valves[i] = open;
        }
        cursor
            .observe_trim(
                controller.progress_observation(),
                engine.progress_observation(input),
                Some(mass),
                input.now_ms,
                update.fault.as_deref(),
            )
            .unwrap();
        if controller.phase() == TrimPhase::VentOpening {
            let current = cursor
                .snapshot()
                .steps
                .iter()
                .find(|s| Some(&s.id) == cursor.snapshot().current_step.as_ref())
                .unwrap();
            assert_eq!(
                current
                    .watch
                    .iter()
                    .find(|w| w.id == "board-output-1")
                    .unwrap()
                    .target,
                Some(Value::Boolean(true))
            );
            assert!(
                cursor.snapshot().cancel_allowed,
                "actual active trim remains safely cancellable"
            );
        }
        if update.completed {
            complete = Some(controller.progress_observation());
            break;
        }
    }
    let actual = complete.expect("actual controller completes after one observed trim pulse");
    assert!(pulsed);
    assert_eq!(actual.pulses, 1);
    assert_eq!(cursor.snapshot().steps.len(), 9);
    assert_eq!(
        cursor.snapshot().current_step.as_deref(),
        Some("fill-record")
    );
    assert_eq!(cursor.snapshot().outcome, Outcome::Running);
    assert_eq!(
        cursor.snapshot().steps.last().unwrap().state,
        StepState::Watching
    );
    assert!(
        cursor.snapshot().steps[..8]
            .iter()
            .all(|s| s.state == StepState::Passed)
    );
    let mut missing = input;
    missing.valves[0] = None;
    assert_eq!(
        cursor
            .seal(TerminalProof::VerifiedFillTrim {
                trim: actual,
                input: missing
            })
            .err(),
        Some(Error::Invalid)
    );
    cursor
        .seal(TerminalProof::VerifiedFillTrim {
            trim: actual,
            input,
        })
        .unwrap();
    assert_eq!(cursor.snapshot().outcome, Outcome::Passed);
    assert!(
        cursor
            .snapshot()
            .steps
            .iter()
            .all(|s| s.state == StepState::Passed)
    );
}
#[test]
fn real_pause_resume_keeps_run_identity_and_requires_new_configuration_evidence() {
    let mut engine = Engine::default();
    engine.config.nitrogen_target_psi = 120.0; // Preserve this low-pressure test fixture.
    engine.config.pressure_ceiling_psi = Some(200.);
    engine.config.maximum_zero_offset_psi = Some(8.);
    engine.nitrous_target_psi = 100.;
    engine.status.phase = Phase::Passed;
    engine.status.nitrogen_passed = true;
    engine.status.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.,
        min_psi: 0.,
        max_psi: 0.,
        noise_psi: 0.,
        samples: 20,
    });
    let mut input = Inputs {
        now_ms: 100,
        pressure: Some(Sample {
            value: 0.,
            at_ms: 100,
        }),
        valves: gse_sequence::CLOSED.map(|open| Some(ValveState { open, at_ms: 100 })),
        interlock: true,
        prelaunch: true,
    };
    let mut effects = engine.request(Action::StartFill, input).unwrap();
    let key = RunKey {
        backend_instance: "1".repeat(32),
        reset_epoch: "2".repeat(16),
        run_id: "7".repeat(32),
    };
    let mut cursor = Cursor::accepted(
        key.clone(),
        Kind::Fill,
        None,
        engine.progress_observation(input),
        &[],
    )
    .unwrap();
    let mut valves = gse_sequence::CLOSED;
    for _ in 0..20 {
        input.now_ms += 100;
        for (i, open) in effects.valves {
            valves[i] = open;
        }
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        input.pressure = Some(Sample {
            value: 0.,
            at_ms: input.now_ms,
        });
        effects = engine.tick(input);
        cursor
            .observe(engine.progress_observation(input), Cause::Tick)
            .unwrap();
        if engine.status.phase == Phase::Filling {
            break;
        }
    }
    assert_eq!(engine.status.phase, Phase::Filling);
    effects = engine.request(Action::PauseFill, input).unwrap();
    cursor
        .observe(engine.progress_observation(input), Cause::PauseAccepted)
        .unwrap();
    for _ in 0..20 {
        input.now_ms += 100;
        for (i, open) in effects.valves {
            valves[i] = open;
        }
        input.valves = valves.map(|open| {
            Some(ValveState {
                open,
                at_ms: input.now_ms,
            })
        });
        input.pressure = Some(Sample {
            value: 0.,
            at_ms: input.now_ms,
        });
        effects = engine.tick(input);
        cursor
            .observe(engine.progress_observation(input), Cause::Tick)
            .unwrap();
        if engine.status.phase == Phase::Paused {
            break;
        }
    }
    assert_eq!(cursor.snapshot().outcome, Outcome::Paused);
    engine.request(Action::StartFill, input).unwrap();
    cursor
        .observe(engine.progress_observation(input), Cause::ResumeAccepted)
        .unwrap();
    assert_eq!(cursor.snapshot().key, key);
    let current = cursor.snapshot().current_step.as_ref().unwrap();
    assert!(current.starts_with("control-resume-"));
    assert_eq!(
        cursor
            .snapshot()
            .steps
            .iter()
            .find(|s| &s.id == current)
            .unwrap()
            .state,
        StepState::Watching
    );
    assert_eq!(cursor.snapshot().next_step.as_deref(), Some("fill-target"));
}
#[test]
fn cancel_submission_waits_for_actual_engine_confirmation() {
    let (mut engine, mut input, mut cursor) = fixture();
    let mut effects = engine.request(Action::CancelFill, input).unwrap();
    cursor
        .observe(engine.progress_observation(input), Cause::CancelAccepted)
        .unwrap();
    assert_eq!(cursor.snapshot().outcome, Outcome::Cancelling);
    assert_eq!(
        cursor
            .seal(TerminalProof::SafeCancelled(
                engine.progress_observation(input)
            ))
            .err(),
        Some(Error::Invalid)
    );
    // The actual engine dispatches one valve at a time and requires a new
    // causal readback for each one, even when the cached value already matches.
    for _ in 0..6 {
        input.now_ms += 100;
        for (index, open) in effects.valves {
            input.valves[index] = Some(ValveState {
                open,
                at_ms: input.now_ms,
            });
        }
        input.pressure = Some(Sample {
            value: 5.,
            at_ms: input.now_ms,
        });
        effects = engine.tick(input);
        if engine.status.phase == Phase::Cancelled {
            break;
        }
    }
    let actual = engine.progress_observation(input);
    assert_eq!(actual.phase, Phase::Cancelled);
    cursor.observe(actual, Cause::Tick).unwrap();
    assert_ne!(cursor.snapshot().outcome, Outcome::Cancelled);
    cursor.seal(TerminalProof::SafeCancelled(actual)).unwrap();
    assert_eq!(cursor.snapshot().outcome, Outcome::Cancelled);
}
#[test]
fn board_readback_is_not_marked_commanded_and_missing_remains_unknown() {
    let (engine, mut input, mut cursor) = fixture();
    input.valves = [None; 5];
    input.pressure = None;
    cursor
        .observe(engine.progress_observation(input), Cause::Tick)
        .unwrap();
    let current = cursor.snapshot().current_step.as_ref().unwrap();
    let step = cursor
        .snapshot()
        .steps
        .iter()
        .find(|s| &s.id == current)
        .unwrap();
    assert!(
        step.watch
            .iter()
            .all(|w| w.observed.is_none() && w.evidence == Evidence::Unknown)
    );
}
