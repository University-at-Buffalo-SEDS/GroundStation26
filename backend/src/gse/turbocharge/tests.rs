use super::*;
#[test]
fn nominal_instant_fixture_reset_rewinds_delayed_tick_and_production_controller_refuses_it() {
    let wall = Instant::now();
    let old_clock = wall - std::time::Duration::from_millis(10_000);
    let delayed_wall = wall + std::time::Duration::from_millis(350);
    let delayed = delayed_wall.duration_since(old_clock).as_millis() as u64;
    let next_clock = delayed_wall - std::time::Duration::from_millis(10_200);
    let nominal = delayed_wall.duration_since(next_clock).as_millis() as u64;
    assert_eq!((delayed, nominal), (10_350, 10_200));
    let config = Config {
        turbocharge_max_added_mass_kg: Some(0.3),
        pressure_ceiling_psi: Some(1000.0),
        ..Config::default()
    };
    let context = Context {
        reset_generation: 1,
        qualification_generation: 0,
        configuration: [1; 32],
    };
    let input = |now| Inputs {
        now_ms: now,
        pressure: Some(Sample {
            value: 100.0,
            at_ms: now,
        }),
        valves: [Some(ValveState {
            open: false,
            at_ms: now,
        }); 5],
        prelaunch: true,
        interlock: true,
    };
    let (mut controller, _) = Controller::start(
        &config,
        8.5,
        745.0,
        input(10_000),
        Some(Sample {
            value: 8.5,
            at_ms: 10_000,
        }),
        context,
    )
    .unwrap();
    assert!(
        controller
            .tick(
                input(delayed),
                Some(Sample {
                    value: 8.5,
                    at_ms: delayed
                }),
                context
            )
            .cancelled
            .is_none()
    );
    let rollback = controller.tick(
        input(nominal),
        Some(Sample {
            value: 8.5,
            at_ms: nominal,
        }),
        context,
    );
    assert_eq!(
        rollback.cancelled.as_deref(),
        Some("Turbocharge clock regressed; pausing")
    );
    assert!(rollback.effects.valves.iter().all(|(_, open)| !*open));
}

#[test]
fn scalar_receipt_age_survives_mutex_delay_without_committing_stale_history() {
    let clock = Instant::now();
    let source = 1_793_472_388_379;
    let receipt = ValveReceipt {
        source_epoch: 0,
        network_ms: source,
        monotonic_at: clock + std::time::Duration::from_millis(1000),
        simulation_ms: None,
    };
    let mut previous = None;
    assert_eq!(
        scalar_capture_at(clock, 6001, Some(source), receipt, &mut previous),
        None
    );
    assert_eq!(previous, None);
    assert_eq!(
        scalar_capture_at(clock, 6000, Some(source), receipt, &mut previous),
        Some(1000)
    );
    assert_eq!(previous, Some(Stamp::raw(source)));
}
fn observe_valve_pressure_ingress(
    state: &AppState,
    sender: &str,
    rows: &[(String, Vec<Option<f32>>)],
    source_ms: i64,
    receipt_ms: i64,
) {
    super::observe_valve_pressure_ingress(
        state,
        sender,
        rows,
        source_ms,
        ValveReceipt {
            source_epoch: 0,
            network_ms: receipt_ms,
            monotonic_at: Instant::now(),
            simulation_ms: crate::simulation_clock_ms(),
        },
    );
}
#[tokio::test]
async fn firmware_psi_lane_never_uses_chamber_iadc_or_other_sender_and_does_not_renew_replay() {
    let state = crate::state::tests::test_app_state().await;
    let raw = vec![("OX_TANK_PRESSURE".into(), vec![Some(370.0)])];
    observe_valve_pressure_ingress(&state, "DAQ", &raw, 100, 100);
    observe_valve_pressure_ingress(
        &state,
        "VB",
        &[("IADC".into(), vec![Some(745.0)])],
        100,
        100,
    );
    assert!(state.gse.lock().unwrap().valve_pressure.is_none());
    observe_valve_pressure_ingress(&state, "VB", &raw, 100, 100);
    let stamp = {
        let mut rt = state.gse.lock().unwrap();
        rt.observe_pressure(Some(745.0));
        assert_eq!(rt.valve_pressure.unwrap().value, 370.0);
        rt.valve_pressure.unwrap().at_ms
    };
    observe_valve_pressure_ingress(
        &state,
        "VB",
        &[("OX_TANK_PRESSURE".into(), vec![Some(999.0)])],
        100,
        101,
    );
    assert_eq!(
        state.gse.lock().unwrap().valve_pressure.unwrap().at_ms,
        stamp
    );
    assert_eq!(
        state.gse.lock().unwrap().valve_pressure.unwrap().value,
        370.0
    );
    observe_valve_pressure_ingress(&state, "VB", &raw, 99, 102);
    assert!(state.gse.lock().unwrap().valve_pressure.is_none());
    assert_eq!(state.gse.lock().unwrap().valve_pressure_epoch, 1);
}
#[tokio::test]
async fn canonical_source_age_is_retained_and_stale_pressure_cannot_enable_turbocharge() {
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().clock = Instant::now() - std::time::Duration::from_secs(10);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let rows = vec![("OX_TANK_PRESSURE".into(), vec![Some(370.0)])];
    observe_valve_pressure_ingress(&state, "VB", &rows, now - 1500, now);
    let rt = state.gse.lock().unwrap();
    let pressure = rt.valve_pressure.unwrap();
    assert!((1500..=1520).contains(&(rt.now() - pressure.at_ms)));
    drop(rt);
    observe_valve_pressure_ingress(&state, "VB", &rows, now - 5000, now);
    assert_eq!(
        state.gse.lock().unwrap().last_valve_pressure_source_ms,
        Some(Stamp::raw(now - 1500))
    );
    assert_eq!(
        state.gse.lock().unwrap().valve_pressure_epoch,
        0,
        "an out-of-orderUTCpacket is not evidenceofanotherboot"
    );
}
#[tokio::test]
async fn actual_router_sequence_tags_only_nitrogen_open_and_sticky_launch_inhibit_stops_all_outputs()
 {
    actual_router_sequence_case(false, false).await;
}
#[tokio::test]
async fn retained_manual_stop_before_settling_completion_cannot_mint_inventory_evidence() {
    actual_router_sequence_case(true, false).await;
}
#[tokio::test]
async fn missing_raw_pressure_after_nitrogen_open_closes_with_acks_and_holds_without_false_fault() {
    actual_router_sequence_case(false, true).await;
}
async fn actual_router_sequence_case(stop_before_completion: bool, missing_pressure: bool) {
    actual_router_inventory_case(stop_before_completion, missing_pressure, 8.5, 745.0, 0.0).await;
}
#[tokio::test]
async fn near_full_paused_fill_noop_then_actual_turbo_settles_and_qualifies_launch() {
    actual_router_inventory_case(false, false, 8.0, 750.0, 0.1).await;
}
async fn actual_router_inventory_case(
    stop_before_completion: bool,
    missing_pressure: bool,
    target_mass: f32,
    target_pressure: f32,
    inventory_loss: f32,
) {
    let (state, sent, peer) = super::super::tests::button_test_state().await;
    // This fixture exercises configured targets, without a simulation-only
    // calibration full-mass override changing the original inventory goal.
    state.loadcell_calibration.lock().unwrap().full_mass_kg = None;
    let mut targets = state.fill_targets_snapshot();
    targets.nitrous.target_mass_kg = target_mass;
    targets.nitrous.target_pressure_psi = target_pressure;
    state.set_fill_targets(targets);
    let target = state.fill_targets_snapshot().nitrous;
    let inventory = target.target_mass_kg - inventory_loss * target.target_mass_kg.signum();
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    for b in [
        crate::types::Board::GatewayBoard,
        crate::types::Board::ValveBoard,
        crate::types::Board::ActuatorBoard,
        crate::types::Board::DaqBoard,
    ] {
        state.mark_board_seen(
            b.sender_id(),
            crate::telemetry_task::get_current_timestamp_ms(),
        );
    }
    let path = std::env::temp_dir().join(format!("turbo-evidence-{}.json", rand::random::<u128>()));
    let calibration = mass_calibration_signature(&state.loadcell_calibration.lock().unwrap());
    {
        let mut rt = state.gse.lock().unwrap();
        rt.test_now_ms = Some(10_000);
        rt.turbo_audit_path = Some(path.with_extension("audit.json"));
        rt.engine.config.pressure_ceiling_psi = Some(1000.0);
        rt.engine.config.turbocharge_max_added_mass_kg = Some(0.3);
        rt.engine.config.fill_settle_ms = 1000;
        rt.engine.status.phase = Phase::Paused;
        rt.engine.nitrous_target_psi = target.target_pressure_psi;
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.1,
            samples: 50,
        });
        let seed = Inputs {
            now_ms: rt.now(),
            pressure: Some(Sample {
                value: 0.0,
                at_ms: rt.now(),
            }),
            valves: [None; 5],
            prelaunch: true,
            interlock: true,
        };
        rt.engine.request(Action::StartFill, seed).unwrap();
        rt.engine.manual_override();
        rt.engine.status.phase = Phase::Paused;
        assert!(
            rt.engine.nitrous_session(),
            "exercise real retained nitrous inventory safety"
        );
        if inventory_loss > 0.0 {
            rt.observe_pressure(Some(100.0));
        }
        rt.observe_mass(Some(inventory));
        rt.mass_calibration = Some(calibration);
        rt.valve_pressure = Some(Sample {
            value: 100.0,
            at_ms: rt.now(),
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.path = Some(path.clone());
            rt.operational.topology_stable = true;
            rt.operational.startup_configured = true;
            rt.operational.saved.baseline = Some(gse_sequence::Baseline {
                average_psi: 0.0,
                min_psi: 0.0,
                max_psi: 0.0,
                noise_psi: 0.1,
                samples: 50,
            });
            for milestone in [
                Milestone::SelfTest,
                Milestone::NitrogenTest,
                Milestone::FillTarget,
            ] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, 0)
                    .unwrap();
            }
            rt.operational.saved.fill_target_kg = Some(target.target_mass_kg);
        }
    }
    if inventory_loss > 0.0 {
        let generation = super::super::automatic_generation(&state);
        assert!(super::super::consume_fill_noop(
            &state,
            &TelemetryCommand::StartFill
        ));
        assert!(handle_command(&state, &TelemetryCommand::StartFill));
        super::super::tests::pump_test_link(&state, &peer);
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(super::super::automatic_generation(&state), generation);
        assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Paused);
    }
    let original_calibration = state.loadcell_calibration.lock().unwrap().clone();
    state.loadcell_calibration.lock().unwrap().ch1.b = Some(12.0);
    assert!(
        !command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap(),
        "old mass cannot acquire a newly sampled calibration binding"
    );
    handle_command(&state, &TelemetryCommand::Turbocharge);
    assert!(state.gse.lock().unwrap().turbocharge.is_none());
    assert!(sent.lock().unwrap().is_empty());
    *state.loadcell_calibration.lock().unwrap() = original_calibration;
    assert!(command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap());
    assert!(handle_command(&state, &TelemetryCommand::Turbocharge));
    assert!(state.gse.lock().unwrap().turbo_inventory_pending);
    if !crate::runtime_mode::is_hitl() {
        assert!(
            !state
                .gse
                .lock()
                .unwrap()
                .operational
                .saved
                .qualification
                .completed(Milestone::FillTarget),
            "old fill qualification must not survive an unsettled top-up"
        );
    }
    let pending: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path.with_extension("audit.json")).unwrap()).unwrap();
    assert_eq!(pending["state"], "pending");
    let mut actual = [false; 5];
    let mut consumed = 0;
    let mut opened = false;
    let mut settling_ticks = 0;
    let mut stopped_at = None;
    for step in 1..60 {
        super::super::tests::pump_test_link(&state, &peer);
        {
            let commands = sent.lock().unwrap();
            for (kind, bytes) in &commands[consumed..] {
                assert_eq!(bytes.len(), 1);
                assert_ne!(bytes[0] & 0x80, 0);
                let code = bytes[0] & 0x7f;
                let i = (if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 })
                    .find(|i| code == OPEN[*i] || code == CLOSE[*i])
                    .unwrap();
                let open = code == OPEN[i];
                if open {
                    assert_eq!(i, 3, "only nitrogen may open");
                    assert!(actual.iter().all(|v| !*v));
                    opened = true;
                }
                actual[i] = open;
            }
            consumed = commands.len();
        }
        {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(10_000 + step * 100);
            for (key, open) in KEYS.into_iter().zip(actual) {
                rt.observe_valve(key, open);
            }
            rt.observe_mass(Some(if opened {
                inventory + 0.2 * inventory.signum()
            } else {
                inventory
            }));
            rt.mass_calibration = Some(calibration);
            rt.valve_pressure = Some(Sample {
                value: if opened {
                    target.target_pressure_psi
                } else {
                    100.0
                },
                at_ms: rt.now(),
            });
            if missing_pressure && opened {
                rt.valve_pressure = None;
                rt.observe_pressure(Some(2000.0)); // unrelated IADC must never substitute
            }
        }
        if stop_before_completion
            && state
                .gse
                .lock()
                .unwrap()
                .turbocharge
                .as_ref()
                .is_some_and(|c| c.phase() == gse_sequence::turbocharge::Phase::Settling)
        {
            settling_ticks += 1;
            // The next (11th) fresh 100ms sample spans the required1000ms.
            // Without the Stop guard this real controller completes here.
            if settling_ticks == 11 {
                state.manual_abort_intent.request();
                stopped_at = Some(sent.lock().unwrap().len());
            }
        }
        super::super::report_safety(&state);
        // Actual controller→automatic0x80Router→endpoint, with fresh physical reports.
        if missing_pressure && opened {
            super::super::tick(&state, true);
        } else {
            let progressed = {
                let _gate = dispatch_gate();
                tick(&state, true)
            };
            assert!(progressed);
        }
        flush_effects(&state);
        super::super::progress::flush(&state);
        if (missing_pressure
            && opened
            && state.gse.lock().unwrap().engine.status.phase == Phase::Paused)
            || stopped_at.is_some()
            || state.gse.lock().unwrap().turbo_evidence.is_some()
        {
            if state.gse.lock().unwrap().turbo_evidence.is_some() {
                let rt = state.gse.lock().unwrap();
                let progress = rt.progress.current().expect("actual accepted turbo run");
                assert_eq!(progress.outcome, crate::sequence_progress::Outcome::Passed);
                let key = progress.key.clone();
                drop(rt);
                let result = state
                    .sequence_progress
                    .lock()
                    .unwrap()
                    .result(&key)
                    .unwrap();
                assert!(result.steps.iter().all(|step| matches!(
                    step.state,
                    crate::sequence_progress::StepState::Passed
                        | crate::sequence_progress::StepState::Skipped
                )));
                let rt = state.gse.lock().unwrap();
                assert!(rt.progress.error.is_none());
            }
            break;
        }
    }
    if missing_pressure {
        assert!(
            opened,
            "exercise actual admitted nitrogen before telemetry loss"
        );
        {
            let rt = state.gse.lock().unwrap();
            assert_eq!(
                rt.engine.status.phase,
                Phase::Paused,
                "{}",
                rt.engine.status.message
            );
            assert!(rt.valves.iter().all(|v| v.is_some_and(|v| !v.open)));
            assert!(rt.turbocharge.is_none() && rt.turbo_evidence.is_none());
            assert!(rt.turbo_inventory_pending && rt.valve_pressure.is_none());
            if !crate::runtime_mode::is_hitl() {
                assert!(
                    !rt.operational
                        .saved
                        .qualification
                        .completed(Milestone::FillTarget)
                );
            }
        }
        let before = sent.lock().unwrap().len();
        super::super::tick(&state, true);
        super::super::tests::pump_test_link(&state, &peer);
        assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Paused);
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "closed hold must not reopen or fabricate PT"
        );
        assert!(!command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap());
        let audit: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("audit.json")).unwrap())
                .unwrap();
        assert_eq!(audit["state"], "pending");
        std::fs::remove_file(path.with_extension("audit.json")).unwrap();
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
        return;
    }
    if stop_before_completion {
        let before = stopped_at.expect("reach final settling sample before Stop");
        assert!(super::super::manual_stop_pending(&state));
        {
            let rt = state.gse.lock().unwrap();
            assert!(rt.turbocharge.is_none() && rt.turbo_evidence.is_none());
            assert!(rt.turbo_inventory_pending);
            if !crate::runtime_mode::is_hitl() {
                assert!(
                    !rt.operational
                        .saved
                        .qualification
                        .completed(Milestone::FillTarget)
                );
                assert!(rt.operational.saved.turbocharge.is_none());
            }
        }
        let audit: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("audit.json")).unwrap())
                .unwrap();
        assert_eq!(audit["state"], "pending");
        super::super::tick(&state, true);
        super::super::tests::pump_test_link(&state, &peer);
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "Turbo must not compete with retained Stop or emit another control"
        );
        assert!(!command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap());
        std::fs::remove_file(path.with_extension("audit.json")).unwrap();
        if path.exists() {
            std::fs::remove_file(path).unwrap();
        }
        return;
    }
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::Paused);
        assert!(rt.turbo_evidence.is_some());
        assert!(rt.valves.iter().all(|v| v.is_some_and(|v| !v.open)));
    }
    assert!(opened);
    {
        let mut rt = state.gse.lock().unwrap();
        let mass = rt.fresh_mass(rt.now()).unwrap();
        assert!(accepts_mass(&state, &rt, mass));
        rt.mass_source_epoch += 1;
        assert!(
            !accepts_mass(&state, &rt, mass),
            "source restart invalidates original inventory proof"
        );
        rt.mass_source_epoch -= 1;
    }
    assert!(
        command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap(),
        "a settled bounded top-up can be repeated within its ORIGINAL inventory allowance"
    );
    if inventory_loss > 0.0 {
        let rt = state.gse.lock().unwrap();
        let evidence = rt.turbo_evidence.as_ref().unwrap();
        assert!(evidence.valid());
        assert!((evidence.before_mass.value - inventory).abs() < 0.0001);
        assert!((evidence.added_mass_kg - 0.2).abs() < 0.0001);
        if crate::runtime_mode::is_test_fire() {
            assert!(
                super::super::operational_launch_allowed(&state, &rt),
                "actual settled inventory, closed reports and raw750psi must satisfy the TestFire launch gate"
            );
        }
    }
    if inventory_loss > 0.0 {
        let mut rt = state.gse.lock().unwrap();
        let original = rt.valve_pressure.unwrap();
        let anchor = rt.turbo_evidence.as_ref().unwrap().before_mass.value;
        let band = rt.engine.config.turbocharge_pressure_deadband_psi;
        for pressure in [target_pressure, target_pressure - band] {
            rt.valve_pressure = Some(Sample {
                value: pressure,
                ..original
            });
            assert!(accepts_mass(&state, &rt, rt.fresh_mass(rt.now()).unwrap()));
        }
        rt.valve_pressure = Some(Sample {
            value: target_pressure - band - 0.125,
            ..original
        });
        assert!(!accepts_mass(&state, &rt, rt.fresh_mass(rt.now()).unwrap()));
        if crate::runtime_mode::is_test_fire() {
            assert!(!super::super::operational_launch_allowed(&state, &rt));
        }
        assert_eq!(
            rt.turbo_evidence.as_ref().unwrap().before_mass.value,
            anchor
        );
        // Even a mass still in the liquid-only ready band cannot bypass existing Turbo pressure authority.
        let original_mass = rt.mass.unwrap();
        rt.mass = Some(Sample {
            value: target_mass + 0.04,
            ..original_mass
        });
        let pending = rt.turbo_inventory_pending;
        rt.turbo_inventory_pending = false;
        if crate::runtime_mode::is_test_fire() {
            assert!(!super::super::operational_launch_allowed(&state, &rt));
        }
        rt.turbo_inventory_pending = pending;
        rt.mass = Some(original_mass);
        let previous = rt.turbo_evidence.as_ref().unwrap();
        let (repeat, _) = Controller::start_with_inventory(
            &rt.engine.config,
            target_mass,
            target_pressure,
            Inputs {
                now_ms: rt.now(),
                pressure: rt.valve_pressure,
                valves: rt.valves,
                prelaunch: true,
                interlock: true,
            },
            rt.mass,
            context(&state, &rt),
            Some(previous),
        )
        .unwrap();
        assert_eq!(repeat.inventory_anchor().value, anchor);
        rt.valve_pressure = Some(original);
    }
    let before = sent.lock().unwrap().len();
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    *state.state.lock().unwrap() = FlightState::Idle;
    assert!(!command_allowed(&state, &TelemetryCommand::Turbocharge).unwrap());
    handle_command(&state, &TelemetryCommand::Turbocharge);
    super::super::tick(&state, true);
    super::super::tests::pump_test_link(&state, &peer);
    assert_eq!(sent.lock().unwrap().len(), before);
    if !crate::runtime_mode::is_hitl() {
        assert!(
            operational::Saved::load(&path)
                .unwrap()
                .turbocharge
                .is_some()
        );
        std::fs::remove_file(path).unwrap();
    }
}
/// Firmware-sim run g1 race: Turbocharge is cancelled right after its
/// Nitrogen-open command, then the board's in-flight Nitrogen-open report
/// arrives while the cancel is closing. That report must not latch
/// UnsafeSupplyFlow or dump: the pause closes it and holds Paused.
#[tokio::test]
async fn late_nitrogen_open_report_after_turbo_cancel_pauses_closed_without_dump() {
    let (state, sent, peer) = super::super::tests::button_test_state().await;
    state.loadcell_calibration.lock().unwrap().full_mass_kg = None;
    let mut targets = state.fill_targets_snapshot();
    targets.nitrous.target_mass_kg = 8.5;
    targets.nitrous.target_pressure_psi = 745.0;
    state.set_fill_targets(targets);
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    for b in [
        crate::types::Board::GatewayBoard,
        crate::types::Board::ValveBoard,
        crate::types::Board::ActuatorBoard,
        crate::types::Board::DaqBoard,
    ] {
        state.mark_board_seen(
            b.sender_id(),
            crate::telemetry_task::get_current_timestamp_ms(),
        );
    }
    let path =
        std::env::temp_dir().join(format!("turbo-late-report-{}.json", rand::random::<u128>()));
    let calibration = mass_calibration_signature(&state.loadcell_calibration.lock().unwrap());
    {
        let mut rt = state.gse.lock().unwrap();
        rt.test_now_ms = Some(10_000);
        rt.turbo_audit_path = Some(path.with_extension("audit.json"));
        rt.engine.config.pressure_ceiling_psi = Some(1000.0);
        rt.engine.config.turbocharge_max_added_mass_kg = Some(0.3);
        rt.engine.config.fill_settle_ms = 1000;
        rt.engine.status.phase = Phase::Paused;
        rt.engine.nitrous_target_psi = 745.0;
        rt.engine.status.nitrogen_passed = true;
        rt.engine.status.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.1,
            samples: 50,
        });
        let seed = Inputs {
            now_ms: rt.now(),
            pressure: Some(Sample {
                value: 0.0,
                at_ms: rt.now(),
            }),
            valves: [None; 5],
            prelaunch: true,
            interlock: true,
        };
        rt.engine.request(Action::StartFill, seed).unwrap();
        rt.engine.manual_override();
        rt.engine.status.phase = Phase::Paused;
        rt.observe_mass(Some(8.5));
        rt.mass_calibration = Some(calibration);
        rt.valve_pressure = Some(Sample {
            value: 100.0,
            at_ms: rt.now(),
        });
        if !crate::runtime_mode::is_hitl() {
            rt.operational.path = Some(path.clone());
            rt.operational.topology_stable = true;
            rt.operational.startup_configured = true;
            rt.operational.saved.baseline = rt.engine.status.baseline.clone();
            for milestone in [
                Milestone::SelfTest,
                Milestone::NitrogenTest,
                Milestone::FillTarget,
            ] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, 0)
                    .unwrap();
            }
            rt.operational.saved.fill_target_kg = Some(8.5);
        }
    }
    assert!(handle_command(&state, &TelemetryCommand::Turbocharge));
    assert!(
        state.gse.lock().unwrap().turbocharge.is_some(),
        "{}",
        state.gse.lock().unwrap().engine.status.message
    );
    let mut actual = [false; 5];
    let mut consumed = 0;
    let mut nitrogen_commanded_open = false;
    let mut late_report_delivered = false;
    let mut relief_commanded = false;
    for step in 1..200u64 {
        super::super::tests::pump_test_link(&state, &peer);
        {
            let commands = sent.lock().unwrap();
            for (kind, bytes) in &commands[consumed..] {
                let code = bytes[0] & 0x7f;
                let i = (if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 })
                    .find(|i| code == OPEN[*i] || code == CLOSE[*i])
                    .unwrap();
                let open = code == OPEN[i];
                relief_commanded |= open && (i == 1 || i == 2);
                if (i, open) == (3, true) {
                    // The board has not applied it yet.
                    nitrogen_commanded_open = true;
                    continue;
                }
                if !(i == 3 && !late_report_delivered && nitrogen_commanded_open) {
                    actual[i] = open;
                }
            }
            consumed = commands.len();
        }
        let phase = {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(10_000 + step * 100);
            let cancelled = nitrogen_commanded_open && rt.turbocharge.is_none();
            if cancelled && !late_report_delivered {
                // The Nitrogen-open command was executed after all.
                actual[3] = true;
                late_report_delivered = true;
            } else if late_report_delivered && actual[3] {
                // ...and the cancel's queued close follows it.
                actual[3] = false;
            }
            for (key, open) in KEYS.into_iter().zip(actual) {
                rt.observe_valve(key, open);
            }
            rt.observe_mass(Some(8.5));
            rt.mass_calibration = Some(calibration);
            // A non-safety cancel cause: raw valve-board pressure goes
            // missing right after the Nitrogen-open command.
            rt.valve_pressure =
                (!nitrogen_commanded_open || late_report_delivered).then_some(Sample {
                    value: 100.0,
                    at_ms: rt.now(),
                });
            rt.engine.status.phase
        };
        let _ = phase;
        super::super::report_safety(&state);
        super::super::tick(&state, true);
        flush_effects(&state);
        let rt = state.gse.lock().unwrap();
        assert_ne!(
            rt.engine.status.phase,
            Phase::Fault,
            "{}",
            rt.engine.status.message
        );
        if !crate::runtime_mode::is_hitl() {
            assert_eq!(rt.operational.saved.qualification.fault(), None);
        }
        if late_report_delivered && rt.engine.status.phase == Phase::Paused {
            break;
        }
    }
    assert!(nitrogen_commanded_open && late_report_delivered);
    assert!(!relief_commanded, "no vent or dump may be commanded");
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(
            rt.engine.status.phase,
            Phase::Paused,
            "{}",
            rt.engine.status.message
        );
        assert!(rt.engine.failure().is_some());
        assert!(rt.valves.iter().all(|v| v.is_some_and(|v| !v.open)));
        if !crate::runtime_mode::is_hitl() {
            assert!(!super::super::operational_launch_allowed(&state, &rt));
        }
    }
    let _ = std::fs::remove_file(path.with_extension("audit.json"));
    let _ = std::fs::remove_file(path);
}
#[test]
fn pressure_target_stops_short_liquid_fill_with_fresh_ack_gated_pause_not_qualification() {
    let mut rt = Runtime::default();
    rt.engine.status.phase = Phase::Filling;
    rt.engine.nitrous_target_psi = 745.0;
    rt.observe_pressure(Some(999.0));
    let input = Inputs {
        now_ms: 1000,
        pressure: Some(Sample {
            value: 999.0,
            at_ms: 1000,
        }),
        valves: [None; 5],
        prelaunch: true,
        interlock: true,
    };
    assert!(
        pressure_cutoff(&mut rt, input).is_none(),
        "GS-calibratedIADC cannot substitute for VB psi"
    );
    rt.valve_pressure = Some(Sample {
        value: 745.0,
        at_ms: 1000,
    });
    let effects = pressure_cutoff(&mut rt, input).unwrap();
    assert!(!effects.valves.is_empty());
    assert!(effects.valves.iter().all(|(_, open)| !*open));
    assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
    // Closing still enforces the session ceiling, so the engine's own
    // pressure must be below it for the closure to complete.
    let input = Inputs {
        pressure: Some(Sample {
            value: 100.0,
            at_ms: 1000,
        }),
        ..input
    };
    rt.engine.tick(input);
    assert_eq!(
        rt.engine.status.phase,
        Phase::PauseSetup,
        "intent is not confirmation"
    );
    let confirmed = Inputs {
        now_ms: 1001,
        valves: [Some(ValveState {
            open: false,
            at_ms: 1001,
        }); 5],
        ..input
    };
    for step in 0..5 {
        rt.engine.tick(Inputs {
            now_ms: 1001 + step,
            valves: [Some(ValveState {
                open: false,
                at_ms: 1001 + step,
            }); 5],
            ..confirmed
        });
    }
    assert_eq!(rt.engine.status.phase, Phase::Paused);
    if !crate::runtime_mode::is_hitl() {
        assert!(rt.operational.target_reached.is_none());
    }
}
#[tokio::test]
async fn operator_pause_cancels_turbo_and_ack_gates_closed_without_erasing_pending_inventory() {
    let (state, sent, peer) = super::super::tests::button_test_state().await;
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    let mut pressure_calibration = state.loadcell_calibration.lock().unwrap().clone();
    pressure_calibration.iadc.m = Some(5.0);
    pressure_calibration.iadc.b = Some(150.0);
    pressure_calibration.iadc_fit = None;
    pressure_calibration.iadc_zero_raw = None;
    let recalibrated = crate::loadcell::calibrated_sensor_value(
        &pressure_calibration,
        crate::loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE,
        370.0,
    )
    .unwrap();
    assert_eq!(recalibrated, 2000.0);
    let mut rt = state.gse.lock().unwrap();
    rt.test_now_ms = Some(1_000);
    rt.engine.status.phase = Phase::Turbocharge;
    rt.turbo_inventory_pending = true;
    let now = rt.now();
    let context = Context {
        reset_generation: super::super::automatic_generation(&state),
        qualification_generation: 0,
        configuration: [0; 32],
    };
    let config = Config {
        turbocharge_max_added_mass_kg: Some(0.3),
        pressure_ceiling_psi: Some(1000.0),
        ..rt.engine.config.clone()
    };
    rt.engine.config = config.clone();
    rt.engine.status.phase = Phase::Passed;
    rt.engine.status.nitrogen_passed = true;
    rt.engine.status.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.0,
        min_psi: 0.0,
        max_psi: 0.0,
        noise_psi: 0.1,
        samples: 50,
    });
    rt.engine.nitrous_target_psi = 745.0;
    rt.engine
        .request(
            Action::StartFill,
            Inputs {
                now_ms: now,
                pressure: Some(Sample {
                    value: 0.0,
                    at_ms: now,
                }),
                valves: [None; 5],
                prelaunch: true,
                interlock: true,
            },
        )
        .unwrap();
    rt.engine.manual_override();
    assert!(
        rt.engine.nitrous_session(),
        "Turbo must start from a real nitrous-fill session"
    );
    rt.engine.status.phase = Phase::Turbocharge;
    rt.observe_pressure(Some(recalibrated));
    rt.valve_pressure = Some(Sample {
        value: 370.0,
        at_ms: now,
    });
    let input = Inputs {
        now_ms: now,
        pressure: Some(Sample {
            value: 100.0,
            at_ms: now,
        }),
        valves: [None; 5],
        prelaunch: true,
        interlock: true,
    };
    rt.turbocharge = Some(
        Controller::start(
            &config,
            8.5,
            745.0,
            input,
            Some(Sample {
                value: 8.5,
                at_ms: now,
            }),
            context,
        )
        .unwrap()
        .0,
    );
    drop(rt);
    super::super::report_safety(&state);
    assert_ne!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault,
        "unrelated IADC spike cannot fault raw-VB Turbocharge"
    );
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::PauseFill),
        Some(true)
    );
    assert!(handle_command(&state, &TelemetryCommand::PauseFill));
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::PauseSetup
    );
    for step in 1..=6 {
        super::super::tests::pump_test_link(&state, &peer);
        let effects = {
            let mut rt = state.gse.lock().unwrap();
            rt.test_now_ms = Some(1_000 + step * 10);
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            let input = rt.input(true, true);
            rt.engine.tick(input)
        };
        {
            let _gate = dispatch_gate();
            apply(&state, effects);
        }
        flush_effects(&state);
    }
    super::super::tests::pump_test_link(&state, &peer);
    let rt = state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::Paused);
    assert!(rt.turbocharge.is_none() && rt.turbo_evidence.is_none() && rt.turbo_inventory_pending);
    drop(rt);
    super::super::report_safety(&state);
    {
        let mut rt = state.gse.lock().unwrap();
        assert_eq!(rt.pressure.unwrap().value, 2000.0);
        let input = rt.input(true, true);
        assert_eq!(input.pressure.unwrap().value, 370.0);
        rt.engine.tick(input);
        assert_eq!(rt.engine.status.phase, Phase::Paused);
        rt.valve_pressure = None;
    }
    {
        let _gate = dispatch_gate();
        assert!(guard_closed_pressure(&state));
    }
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Paused,
        "missing raw pressure must hold closed, not fault from IADC fallback"
    );
    assert!(!sent.lock().unwrap().is_empty());
    assert!(
        sent.lock()
            .unwrap()
            .iter()
            .all(|(_, bytes)| bytes.len() == 1
                && bytes[0] & 0x80 != 0
                && CLOSE.contains(&(bytes[0] & 0x7f)))
    );
    {
        let mut rt = state.gse.lock().unwrap();
        rt.valve_pressure = Some(Sample {
            value: 2000.0,
            at_ms: rt.now(),
        });
    }
    {
        let _gate = dispatch_gate();
        assert!(guard_closed_pressure(&state));
    }
    flush_effects(&state);
    super::super::tests::pump_test_link(&state, &peer);
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault,
        "actual fresh canonical VB overpressure retains severe relief"
    );
    assert_ne!(*state.state.lock().unwrap(), FlightState::Aborted);
    assert!(
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(kind, _)| kind == "ACTUATOR_COMMAND")
            .all(|(_, bytes)| !matches!(bytes[0] & 0x7f, 9 | 10)),
        "severe relief may never open either supply"
    );
}
#[tokio::test]
async fn cold_flow_target_only_edit_does_not_change_actual_turbo_binding_bytes() {
    let state = crate::state::tests::test_app_state().await;
    let mut rt = state.gse.lock().unwrap();
    rt.engine.config.cold_flow_target_psi = None;
    let binding = capture_binding(&state, &rt).0;
    let c = &rt.engine.config;
    // Current Turbo binding projection: the pressure deadband is intentionally bound.
    let current_projection = serde_json::json!({"nitrogen_target_psi":c.nitrogen_target_psi,"nitrogen_steps":c.nitrogen_steps,"fill_overfill_kg":c.fill_overfill_kg,"fill_tolerance_kg":c.fill_tolerance_kg,"fill_settle_ms":c.fill_settle_ms,"launch_mass_min_kg":c.launch_mass_min_kg,"launch_mass_max_kg":c.launch_mass_max_kg,"turbocharge_max_added_mass_kg":c.turbocharge_max_added_mass_kg,"turbocharge_pressure_deadband_psi":c.turbocharge_pressure_deadband_psi,"pressure_step_psi":c.pressure_step_psi,"pressure_ceiling_psi":c.pressure_ceiling_psi,"maximum_zero_offset_psi":c.maximum_zero_offset_psi,"dry_self_test_confirmed":c.dry_self_test_confirmed,"grouped_panel":c.grouped_panel});
    let mut expected = binding.clone();
    expected["config"] = current_projection;
    let expected = serde_json::to_vec(&expected).unwrap();
    let before = serde_json::to_vec(&binding).unwrap();
    assert_eq!(before, expected);
    rt.engine.config.cold_flow_target_psi = Some(95.);
    let after = serde_json::to_vec(&capture_binding(&state, &rt).0).unwrap();
    assert_eq!(before, after);
    assert_eq!(
        ring::digest::digest(&ring::digest::SHA256, &before).as_ref(),
        ring::digest::digest(&ring::digest::SHA256, &after).as_ref()
    );
    println!(
        "COLD_FLOW_CONTROL current_turbo_binding_projection=IDENTICAL cold_target_only=INERT deadband=BOUND"
    );
    let original = rt.engine.config.clone();
    let mutations: [fn(&mut Config); 14] = [
        |c| c.nitrogen_target_psi += 1.,
        |c| c.turbocharge_pressure_deadband_psi = 16.,
        |c| {
            c.nitrogen_steps = vec![gse_sequence::NitrogenStep {
                target_psi: 35.,
                settle_ms: 4000,
                hold_ms: 5000,
            }]
        },
        |c| c.fill_overfill_kg = 0.06,
        |c| c.fill_tolerance_kg = 0.06,
        |c| c.fill_settle_ms = 4000,
        |c| c.launch_mass_min_kg = 3.5,
        |c| c.launch_mass_max_kg = 9.5,
        |c| c.turbocharge_max_added_mass_kg = Some(0.3),
        |c| c.pressure_step_psi += 1.,
        |c| c.pressure_ceiling_psi = Some(500.),
        |c| c.maximum_zero_offset_psi = Some(9.),
        |c| c.dry_self_test_confirmed = !c.dry_self_test_confirmed,
        |c| c.grouped_panel = !c.grouped_panel,
    ];
    for mutate in mutations {
        let mut changed = original.clone();
        mutate(&mut changed);
        assert_ne!(
            config_for_binding(&original),
            config_for_binding(&changed),
            "Every preexisting config field must remain bound"
        );
        assert!(!only_cold_target_changed(&original, &changed));
    }
}

/// The proximity lock's automatic pause during a turbocharge: the operator's
/// Pause fill path (the turbo ends, the engine closes everything).
#[tokio::test]
async fn proximity_in_range_pauses_turbocharge_like_the_operator() {
    let (state, sent, _peer) = super::super::tests::button_test_state().await;
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    let mut pressure_calibration = state.loadcell_calibration.lock().unwrap().clone();
    pressure_calibration.iadc.m = Some(5.0);
    pressure_calibration.iadc.b = Some(150.0);
    pressure_calibration.iadc_fit = None;
    pressure_calibration.iadc_zero_raw = None;
    let recalibrated = crate::loadcell::calibrated_sensor_value(
        &pressure_calibration,
        crate::loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE,
        370.0,
    )
    .unwrap();
    assert_eq!(recalibrated, 2000.0);
    let mut rt = state.gse.lock().unwrap();
    rt.test_now_ms = Some(1_000);
    rt.engine.status.phase = Phase::Turbocharge;
    rt.turbo_inventory_pending = true;
    let now = rt.now();
    let context = Context {
        reset_generation: super::super::automatic_generation(&state),
        qualification_generation: 0,
        configuration: [0; 32],
    };
    let config = Config {
        turbocharge_max_added_mass_kg: Some(0.3),
        pressure_ceiling_psi: Some(1000.0),
        ..rt.engine.config.clone()
    };
    rt.engine.config = config.clone();
    rt.engine.status.phase = Phase::Passed;
    rt.engine.status.nitrogen_passed = true;
    rt.engine.status.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.0,
        min_psi: 0.0,
        max_psi: 0.0,
        noise_psi: 0.1,
        samples: 50,
    });
    rt.engine.nitrous_target_psi = 745.0;
    rt.engine
        .request(
            Action::StartFill,
            Inputs {
                now_ms: now,
                pressure: Some(Sample {
                    value: 0.0,
                    at_ms: now,
                }),
                valves: [None; 5],
                prelaunch: true,
                interlock: true,
            },
        )
        .unwrap();
    rt.engine.manual_override();
    assert!(
        rt.engine.nitrous_session(),
        "Turbo must start from a real nitrous-fill session"
    );
    rt.engine.status.phase = Phase::Turbocharge;
    rt.observe_pressure(Some(recalibrated));
    rt.valve_pressure = Some(Sample {
        value: 370.0,
        at_ms: now,
    });
    let input = Inputs {
        now_ms: now,
        pressure: Some(Sample {
            value: 100.0,
            at_ms: now,
        }),
        valves: [None; 5],
        prelaunch: true,
        interlock: true,
    };
    rt.turbocharge = Some(
        Controller::start(
            &config,
            8.5,
            745.0,
            input,
            Some(Sample {
                value: 8.5,
                at_ms: now,
            }),
            context,
        )
        .unwrap()
        .0,
    );
    drop(rt);
    super::super::report_safety(&state);
    assert_ne!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault,
        "unrelated IADC spike cannot fault raw-VB Turbocharge"
    );
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::PauseFill),
        Some(true)
    );
    let before = sent.lock().unwrap().len();
    crate::proximity_lock::test_support::lock_with_device(&state, serde_json::json!({}), None);
    crate::proximity_lock::apply_auto_pause(&state, std::time::Instant::now());
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Turbocharge,
        "an unknown device only warns"
    );
    crate::proximity_lock::test_support::lock_with_device(
        &state,
        serde_json::json!({}),
        Some(true),
    );
    crate::proximity_lock::apply_auto_pause(&state, std::time::Instant::now());
    let rt = state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
    assert!(rt.turbocharge.is_none());
    drop(rt);
    assert!(
        sent.lock().unwrap()[before..]
            .iter()
            .all(|(_, bytes)| CLOSE.contains(&(bytes[0] & 0x7f))),
        "the pause only closes"
    );
}
