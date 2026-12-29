#[test]
fn hitl_nitrogen_override_needs_interlock_closed_supplies_and_an_empty_tank() {
    use super::*;
    let mut rt = Runtime::default();
    rt.engine.config.maximum_zero_offset_psi = Some(8.0);
    let now = rt.now();
    rt.pressure = Some(Sample {
        value: 3.0,
        at_ms: now,
    });
    let valve = |open| Some(ValveState { open, at_ms: now });
    rt.valves = [
        valve(false),
        valve(false),
        valve(false),
        valve(true),
        valve(false),
    ];
    assert!(
        hitl_nitrogen_override_blocker(&rt, true, now)
            .unwrap()
            .contains("supply valves")
    );
    rt.valves[3] = valve(false);
    assert!(
        hitl_nitrogen_override_blocker(&rt, false, now)
            .unwrap()
            .contains("interlock")
    );
    rt.pressure = Some(Sample {
        value: 40.0,
        at_ms: now,
    });
    assert!(
        hitl_nitrogen_override_blocker(&rt, true, now)
            .unwrap()
            .contains("empty-tank limit")
    );
    rt.pressure = Some(Sample {
        value: 3.0,
        at_ms: now,
    });
    assert_eq!(hitl_nitrogen_override_blocker(&rt, true, now), None);
}
#[test]
fn a_supply_interlock_refusal_names_the_valve_that_must_read_closed() {
    use super::*;
    let mut rt = Runtime::default();
    let now = 10_000;
    let valve = |open, at_ms| Some(ValveState { open, at_ms });
    // Nitrogen closed but its report is 6 s old: Nitrous may not open.
    rt.valves = [
        None,
        None,
        None,
        valve(false, now - 6_000),
        valve(false, now),
    ];
    assert!(
        supply_refusal_at(&rt, now, &TelemetryCommand::Nitrous)
            .unwrap()
            .contains("Nitrogen must read closed")
    );
    // A fresh closed Nitrogen admits it; closes are never refused.
    rt.valves[3] = valve(false, now - 500);
    assert_eq!(
        supply_refusal_at(&rt, now, &TelemetryCommand::Nitrous),
        None
    );
    assert_eq!(
        supply_refusal_at(&rt, now, &TelemetryCommand::NitrousClose),
        None
    );
    // Nitrogen needs a fresh closed Nitrous.
    rt.valves[4] = None;
    assert!(
        supply_refusal_at(&rt, now, &TelemetryCommand::Nitrogen)
            .unwrap()
            .contains("Nitrous must read closed")
    );
}
#[test]
fn completion_valve_snapshot_retains_only_fresh_actual_open_and_closed() {
    use super::*;
    let input = Inputs {
        now_ms: 8000,
        pressure: None,
        valves: [
            Some(ValveState {
                open: true,
                at_ms: 7999,
            }),
            Some(ValveState {
                open: false,
                at_ms: 3000,
            }),
            None,
            Some(ValveState {
                open: false,
                at_ms: 2999,
            }),
            Some(ValveState {
                open: false,
                at_ms: 8001,
            }),
        ],
        prelaunch: false,
        interlock: false,
    };
    assert_eq!(
        completion_valve_snapshot(input),
        [Some(true), Some(false), None, None, None]
    );
}
#[test]
fn template_switch_waits_for_local_reset_receipts() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let mut runtime = super::Runtime::default();
    assert!(runtime.checklist_definition_edit_allowed());
    runtime
        .operational
        .saved
        .pending_checklists
        .push(crate::checklists::CompletionEvent {
            id: "0".repeat(80),
            sequence: crate::checklists::Sequence::ValveSelfTest,
            at_ms: 0,
            action: crate::checklists::CompletionAction::Clear,
        });
    assert!(!runtime.checklist_definition_edit_allowed());
    runtime.operational.saved.pending_checklists.clear();
    assert!(runtime.checklist_definition_edit_allowed());
}
#[test]
fn committed_fire_pilot_clock_advances_a_paused_hold_but_qualification_does_not() {
    let mut engine = Engine::default();
    engine.status.phase = Phase::Paused;
    assert!(
        engine.active(),
        "The filled-tank hold still owns GSE controls"
    );
    assert!(!pilot_clock_allowed(engine.active(), false, false));
    assert!(pilot_clock_allowed(engine.active(), true, false));
    // The former !Engine::active guard rejected this genuine Fire case.
    let old_guard_allowed = !engine.active();
    assert!(!old_guard_allowed);
}
#[tokio::test]
async fn hitl_pilot_clock_wrapper_keeps_the_original_active_engine_guard() {
    crate::mode_suite!(Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().engine.status.phase = Phase::Paused;
    assert!(!pilot_report_can_advance_launch_clock(&state));
    state.gse.lock().unwrap().engine.status.phase = Phase::Idle;
    assert!(pilot_report_can_advance_launch_clock(&state));
}
#[test]
fn pilot_clock_guard_preserves_hitl_and_inactive_behavior() {
    for fire in [false, true] {
        assert!(!pilot_clock_allowed(true, fire, true));
        assert!(pilot_clock_allowed(false, fire, true));
        assert!(pilot_clock_allowed(false, fire, false));
    }
}
#[test]
fn quantized_automatic_target_cutoff_keeps_the_existing_qualification_tolerance() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let mut runtime = Runtime::default();
    let target = 5.0;
    let quantized_mass = target * 0.996;
    assert!(quantized_mass < target);
    assert!(runtime.fill_cutoff.target_met(quantized_mass, target));
    remember_automatic_cutoff_target(&mut runtime, quantized_mass, target);
    assert_eq!(runtime.operational.target_reached, Some(target));
    assert!(
        !runtime
            .operational
            .saved
            .qualification
            .completed(Milestone::FillTarget),
        "The candidate alone must not grant qualification before fresh mass and valve ACKs"
    );
}
#[test]
fn below_target_plateau_and_invalid_inputs_do_not_record_a_fill_target() {
    crate::mode_suite!(Normal, TestFire, Testing);
    for (mass, target) in [
        (4.9, 5.0),
        (f32::NAN, 5.0),
        (f32::INFINITY, 5.0),
        (5.0, f32::NAN),
        (5.0, f32::INFINITY),
        (0.0, 0.0),
        (-4.0, -5.0),
    ] {
        let mut runtime = Runtime::default();
        remember_automatic_cutoff_target(&mut runtime, mass, target);
        assert_eq!(runtime.operational.target_reached, None, "{mass}/{target}");
    }
}
#[test]
fn precision_inputs_keep_source_age_and_replays_cannot_create_settled_samples() {
    let utc = 1_798_000_000_000;
    let mut previous = None;
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc - 1500)), utc, 5000, &mut previous),
        Some(3500)
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc - 1500)), utc + 100, 5100, &mut previous),
        None
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc - 3000)), utc, 5000, &mut previous),
        None
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc + 101)), utc, 5000, &mut previous),
        None
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc - 100)), utc, 5000, &mut previous),
        Some(4900)
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(utc - 200)), utc, 5000, &mut previous),
        None
    );
    let mut previous = None;
    assert_eq!(
        source_sample_at(Some(Stamp::raw(1234)), utc, 5000, &mut previous),
        Some(5000)
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(1234)), utc + 100, 5100, &mut previous),
        None
    );
    assert_eq!(
        source_sample_at(Some(Stamp::raw(1235)), utc + 100, 5100, &mut previous),
        Some(5100)
    );
}
/// After a 4 h step back of the network clock, a capture stamped in the
/// new epoch is newer than every pre-step capture and is aged by its
/// receipt reading; a late copy stamped before the step stays older.
#[test]
fn captures_order_by_epoch_across_a_network_clock_step_back() {
    let utc = 1_798_000_000_000;
    let mut previous = None;
    assert_eq!(
        source_sample_at(Some(Stamp::new(3, utc)), utc + 100, 5000, &mut previous),
        Some(4900)
    );
    let after = utc - 4 * 3_600_000 + 1_000;
    assert_eq!(
        source_sample_at(Some(Stamp::new(4, after)), after + 200, 6000, &mut previous),
        Some(5800),
        "the post-step capture is newer"
    );
    assert_eq!(previous, Some(Stamp::new(4, after)));
    // A late pre-step copy: 900 ms old by its own time base, yet older.
    assert_eq!(
        source_sample_at(
            Some(Stamp::new(3, utc + 50)),
            utc + 950,
            6100,
            &mut previous
        ),
        None
    );
}
#[tokio::test]
async fn replayed_valve_capture_does_not_acknowledge_a_new_target() {
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().clock = Instant::now() - std::time::Duration::from_secs(5);
    let utc = 1_798_000_000_000;
    assert!(state.set_umbilical_valve_state_source(0, false, utc - 1000, utc, 11));
    let before = state.gse.lock().unwrap().valves[0].unwrap().at_ms;
    state.set_pending_umbilical_valve_state(0, false);
    assert!(!state.set_umbilical_valve_state_source(0, false, utc - 1000, utc + 100, 11));
    assert_eq!(state.gse.lock().unwrap().valves[0].unwrap().at_ms, before);
    assert_eq!(state.get_pending_umbilical_valve_state(0), Some(false));
    assert!(!state.set_umbilical_valve_state_source(0, true, utc - 3000, utc, 22));
    assert!(state.set_umbilical_valve_state_source(0, false, utc + 1, utc + 1, 33));
}
#[test]
fn precision_band_and_overshoot_are_absolute_and_signed_not_percentage() {
    let config = Config::default();
    for sign in [1.0, -1.0] {
        assert!(fill_mass_in_band(&config, 100.06 * sign, 100.0 * sign));
        assert!(!fill_mass_in_band(&config, 99.6 * sign, 100.0 * sign));
        assert!(!fill_stop_reached(&config, 100.0 * sign, 100.0 * sign));
        assert!(fill_stop_reached(&config, 100.06 * sign, 100.0 * sign));
    }
}
#[test]
fn sequence_clock_uses_only_explicit_simulation_time() {
    assert_eq!(super::sequence_clock_ms(25_000, Some(1_000)), 1_000);
    assert_eq!(super::sequence_clock_ms(26_000, Some(1_000)), 1_000);
    assert_eq!(super::sequence_clock_ms(27_000, Some(2_000)), 2_000);
    assert_eq!(super::sequence_clock_ms(25_000, None), 25_000);
}

use super::*;

#[tokio::test]
async fn clear_abort_rejects_non_aborted_and_active_sequences() {
    let state = crate::state::tests::test_app_state().await;
    for phase in [
        FlightState::Idle,
        FlightState::NitrousFill,
        FlightState::Launch,
        FlightState::Ascent,
    ] {
        *state.state.lock().unwrap() = phase;
        assert_eq!(
            clear_ground_abort(&state).unwrap_err().0,
            StatusCode::CONFLICT
        );
        assert_eq!(state.local_flight_state_snapshot(), phase);
    }
    *state.state.lock().unwrap() = FlightState::Aborted;
    state.gse.lock().unwrap().engine.status.phase = Phase::BaselineSetup;
    assert_eq!(
        clear_ground_abort(&state).unwrap_err().0,
        StatusCode::CONFLICT
    );
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
}

#[tokio::test]
/// After a station Abort the AV bay stays Aborted until an operator Reset:
/// Clear GSE abort clears the ground side only. Round fullnet win2-range:
/// the Clear pressed right after every board showed the Abort wrote Idle
/// (twice) and PB and RF, which apply a newer station FLIGHT_STATE, left
/// Aborted within a second. No FLIGHT_STATE other than Aborted is written.
async fn clear_abort_keeps_the_aborted_flight_state_without_output_commands() {
    let (state, sent, peer) = button_test_state().await;
    *state.state.lock().unwrap() = FlightState::Aborted;
    crate::network_variables::set_flight_state(
        state.topology_router.get().unwrap(),
        FlightState::Aborted as u8,
    )
    .unwrap();
    let clock = state.launch_clock_snapshot();
    let hitl = crate::runtime_mode::is_hitl();
    let path = std::env::temp_dir().join(format!("gs-clear-abort-{}.json", std::process::id()));
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.fault(0, "Operator abort");
        rt.engine.config.dry_self_test_confirmed = true;
        if !hitl {
            rt.operational.path = Some(path.clone());
            rt.operational
                .saved
                .qualification
                .latch(Fault::TopologyLost);
        }
    }
    clear_ground_abort(&state).unwrap();
    for _ in 0..10 {
        tick(&state, true);
    }
    pump_test_link(&state, &peer);
    let cached = state
        .topology_router
        .get()
        .unwrap()
        .cached_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .expect("reconnecting nodes keep the station's Aborted value");
    assert_eq!(
        cached.payload(),
        &[FlightState::Aborted as u8],
        "no FLIGHT_STATE other than Aborted until Reset"
    );
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
    // The persisted default store is process-global and other parallel
    // tests legitimately update it through their independent AppStates.
    // The router cache above is this station's reconnection contract.
    assert_eq!(state.launch_clock_snapshot(), clock);
    assert!(
        sent.lock().unwrap().is_empty(),
        "clearing must not actuate outputs"
    );
    let rt = state.gse.lock().unwrap();
    assert_eq!(rt.engine.status.phase, Phase::Idle);
    assert!(!rt.engine.config.dry_self_test_confirmed);
    if !hitl {
        let saved = operational::Saved::load(&path).unwrap();
        assert!(saved.qualification.fault().is_none());
        assert!(!saved.qualification.completed(Milestone::SelfTest));
        assert_eq!(saved.qualification.generation(), 1);
        assert!(rt.operational.startup_configured);
        std::fs::remove_file(path).unwrap();
    }
}

/// A held SDK core is not a pending Abort: Clear GSE abort waits out the
/// router pass instead of refusing the operator.
#[tokio::test]
async fn clear_abort_waits_out_a_held_sdk_core() {
    crate::mode_suite!(Normal);
    let state = crate::state::tests::test_app_state().await;
    let (router, core) =
        crate::core_busy::hold::router(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    state.topology_router.set(router).unwrap();
    *state.state.lock().unwrap() = FlightState::Aborted;
    let path = std::env::temp_dir().join(format!(
        "gs-clear-abort-busy-{}.json",
        rand::random::<u64>()
    ));
    state.gse.lock().unwrap().operational.path = Some(path.clone());
    let held = core.hold();
    assert_eq!(
        clear_ground_abort(&state),
        Err((
            StatusCode::SERVICE_UNAVAILABLE,
            ROUTER_CORE_BUSY.to_string()
        )),
        "a held core decides nothing; it is never a pending Abort"
    );
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
    let release = held.release_after(std::time::Duration::from_millis(60));
    clear_ground_abort_waiting_out_core(&state).await.unwrap();
    release.join().unwrap();
    // Cleared on the ground; the station Abort stays until Reset.
    assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Idle);
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
    let _ = std::fs::remove_file(path);
}
#[tokio::test]
async fn clear_abort_without_network_time_preserves_latched_state() {
    let state = crate::state::tests::test_app_state().await;
    state.set_local_flight_state(FlightState::Aborted);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    state.topology_router.set(router).unwrap();
    let hitl = crate::runtime_mode::is_hitl();
    let saved = (!hitl)
        .then(|| serde_json::to_value(&state.gse.lock().unwrap().operational.saved).unwrap());
    let error = clear_ground_abort(&state).unwrap_err();
    assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(error.1.contains("synchronized network time"));
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
    if let Some(saved) = saved {
        assert_eq!(
            serde_json::to_value(&state.gse.lock().unwrap().operational.saved).unwrap(),
            saved
        );
    }
}

pub(super) type TestCommands = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

pub(super) async fn button_test_state()
-> (Arc<AppState>, TestCommands, Arc<sedsnet::router::Router>) {
    button_test_state_observed(None).await
}
pub(super) async fn button_test_state_observed(
    observer: Option<FillRecordingTestObserver>,
) -> (Arc<AppState>, TestCommands, Arc<sedsnet::router::Router>) {
    button_test_state_with(observer, |config| {
        Arc::new(sedsnet::router::Router::new(config))
    })
    .await
}
/// The same station, with a host router whose SDK core a test can hold.
pub(super) async fn button_test_state_holdable() -> (
    Arc<AppState>,
    TestCommands,
    Arc<sedsnet::router::Router>,
    crate::core_busy::hold::Holdable,
) {
    let mut core = None;
    let (state, sent, peer) = button_test_state_with(None, |config| {
        let (router, holdable) = crate::core_busy::hold::router(config);
        core = Some(holdable);
        router
    })
    .await;
    (state, sent, peer, core.unwrap())
}
async fn button_test_state_with(
    observer: Option<FillRecordingTestObserver>,
    make_router: impl FnOnce(sedsnet::router::RouterConfig) -> Arc<sedsnet::router::Router>,
) -> (Arc<AppState>, TestCommands, Arc<sedsnet::router::Router>) {
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = FlightState::Idle;
    let sent: TestCommands = Default::default();
    let endpoints = [
        ("VALVE_BOARD", "VALVE_COMMAND"),
        ("ACTUATOR_BOARD", "ACTUATOR_COMMAND"),
    ]
    .map(|(endpoint, name)| {
        let sent = sent.clone();
        let observer = observer.clone();
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint(endpoint),
            move |packet: &sedsnet::packet::Packet| {
                sent.lock()
                    .unwrap()
                    .push((name.into(), packet.payload().to_vec()));
                if let Some(observer) = &observer {
                    observer(packet);
                }
                Ok(())
            },
        )
    });
    let peer = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new(endpoints).with_sender("GSE_TEST"),
    ));
    let router = make_router(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    let ground_weak = Arc::downgrade(&router);
    let ground_ingress = Arc::new(std::sync::OnceLock::new());
    let ingress = ground_ingress.clone();
    let options = sedsnet::router::RouterSideOptions {
        // Match the deployed CAN/I2C and RF sides: no hop ACKs;
        // ordered end-to-end command ACKs still drive this test link.
        reliable_enabled: false,
        link_local_enabled: true,
        ..Default::default()
    }
    .with_small_packet_transport(128);
    let peer_side = peer.add_side_packed_with_options(
        "test_ground",
        move |bytes| {
            ground_weak
                .upgrade()
                .unwrap()
                .rx_packed_from_side(bytes, *ingress.get().unwrap())
        },
        options.clone(),
    );
    let receiver = peer.clone();
    let ground_side = router.add_side_packed_with_options(
        "test_fill",
        move |bytes| receiver.rx_packed_from_side(bytes, peer_side),
        options,
    );
    ground_ingress.set(ground_side).unwrap();
    peer.announce_discovery().unwrap();
    peer.process_all_queues_with_timeout(0).unwrap();
    state.topology_router.set(router).unwrap();
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.config.maximum_zero_offset_psi = Some(8.0);
        rt.observe_pressure(Some(0.0));
        rt.observe_mass(Some(0.0));
    }
    (state, sent, peer)
}

pub(super) fn pump_test_link(state: &AppState, peer: &sedsnet::router::Router) {
    // Ordered command delivery requires the receiver's protocol ACK queue
    // to be serviced too, just as the board's telemetry worker does.
    for _ in 0..20 {
        peer.process_all_queues_with_timeout(0).unwrap();
        state
            .topology_router
            .get()
            .unwrap()
            .process_all_queues_with_timeout(0)
            .unwrap();
    }
}

#[tokio::test]
async fn manual_handoff_fences_prepared_effects_before_the_requested_command() {
    let (state, sent, peer) = button_test_state().await;
    let prepared = dispatch_gate();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let manual_state = state.clone();
    let manual = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let handled = handle_command(&manual_state, &TelemetryCommand::NitrogenClose);
        finished_tx.send(handled).unwrap();
    });
    started_rx.recv().unwrap();
    assert!(
        finished_rx.try_recv().is_err(),
        "manual cancellation must wait for prepared admission"
    );
    apply(
        &state,
        Effects {
            valves: vec![(3, true)],
            notification: None,
        },
    );
    drop(prepared);
    assert!(
        !finished_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
    );
    manual.join().unwrap();
    // Model the existing outer command dispatch after handle_command(false).
    crate::telemetry_task::queue_controller_command(
        state.topology_router.get().unwrap(),
        crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
        &[12],
    )
    .unwrap();
    pump_test_link(&state, &peer);
    let before = sent.lock().unwrap().clone();
    assert_eq!(
        before,
        vec![
            ("ACTUATOR_COMMAND".into(), vec![9 | 0x80]),
            ("ACTUATOR_COMMAND".into(), vec![12])
        ]
    );
    tick(&state, true);
    pump_test_link(&state, &peer);
    assert_eq!(
        *sent.lock().unwrap(),
        before,
        "cancelled ACK queues and startup must stay inert"
    );
}

pub(super) fn confirm_test_valves(state: &AppState, valves: [bool; 5]) {
    let mut rt = state.gse.lock().unwrap();
    for (key, open) in KEYS.into_iter().zip(valves) {
        rt.observe_valve(key, open);
    }
    rt.observe_pressure(Some(0.0));
    rt.observe_mass(Some(0.0));
}

fn drive_button_phase(
    state: &Arc<AppState>,
    sent: &TestCommands,
    peer: &sedsnet::router::Router,
    done: Phase,
    mass: f32,
) {
    let mut valves = gse_sequence::CLOSED;
    let mut consumed = 0;
    for _ in 0..200 {
        pump_test_link(state, peer);
        {
            let commands = sent.lock().unwrap();
            for (kind, bytes) in &commands[consumed..] {
                assert_eq!(bytes.len(), 1);
                assert_ne!(
                    bytes[0] & 0x80,
                    0,
                    "automatic provenance must survive the wire"
                );
                let command = bytes[0] & 0x7f;
                let indices = if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 };
                let i = indices
                    .into_iter()
                    .find(|i| command == OPEN[*i] || command == CLOSE[*i])
                    .unwrap();
                valves[i] = command == OPEN[i];
            }
            consumed = commands.len();
        }
        {
            let mut rt = state.gse.lock().unwrap();
            let next = rt.now() + 100;
            rt.clock = Instant::now() - std::time::Duration::from_millis(next);
            for (key, open) in KEYS.into_iter().zip(valves) {
                rt.observe_valve(key, open);
            }
            rt.observe_pressure(Some(0.));
            rt.observe_mass(Some(mass));
        }
        tick(state, true);
        let rt = state.gse.lock().unwrap();
        assert_ne!(
            rt.engine.status.phase,
            Phase::Fault,
            "{}",
            rt.engine.status.message
        );
        if rt.engine.status.phase == done && (done != Phase::Filling || valves[4]) {
            return;
        }
    }
    panic!("routed sequence did not reach {done:?}");
}
#[tokio::test]
async fn nitrogen_button_enters_baseline_and_requests_safe_valve_configuration() {
    crate::mode_suite!(Hitl);
    let (state, sent, peer) = button_test_state().await;
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(true)
    );
    assert!(handle_command(&state, &TelemetryCommand::NitrogenTest));
    pump_test_link(&state, &peer);
    assert_eq!(
        *sent.lock().unwrap(),
        vec![("ACTUATOR_COMMAND".into(), vec![12 | 0x80])],
        "serial close admission must precede later targets"
    );
    drive_button_phase(&state, &sent, &peer, Phase::Baseline, 0.);
    assert_eq!(
        sent.lock().unwrap().len(),
        5,
        "all physical targets require reports"
    );
}
#[tokio::test]
async fn fill_button_requires_nitrogen_pass_then_opens_only_after_confirmations_and_stops_at_mass()
{
    crate::mode_suite!(Hitl);
    let (state, sent, peer) = button_test_state().await;
    // Not about the fill mass limit: its 50 kg cell counts as watched.
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .assume_watched_for_test();
    assert!(handle_command(&state, &TelemetryCommand::StartFill));
    assert!(sent.lock().unwrap().is_empty());
    {
        let mut rt = state.gse.lock().unwrap();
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
    assert!(handle_command(&state, &TelemetryCommand::StartFill));
    drive_button_phase(&state, &sent, &peer, Phase::Filling, 0.);
    pump_test_link(&state, &peer);
    assert!(
        sent.lock()
            .unwrap()
            .contains(&("ACTUATOR_COMMAND".into(), vec![10 | 0x80]))
    );
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    {
        let mut rt = state.gse.lock().unwrap();
        let stop = target + target.signum() * rt.engine.config.fill_overfill_kg;
        rt.observe_mass(Some(stop));
    }
    tick(&state, true);
    assert!(state.gse.lock().unwrap().fill_trim.is_some());
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::PauseSetup
    );
    drive_button_phase(&state, &sent, &peer, Phase::Paused, target);
    assert!(state.gse.lock().unwrap().fill_trim.is_none());
    {
        let rt = state.gse.lock().unwrap();
        let now = rt.now();
        assert!(
            rt.valves
                .iter()
                .all(|value| value.is_some_and(|value| !value.open
                    && value.at_ms <= now
                    && now - value.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS)),
            "trim completion requires all five fresh actual closed reports: {:?}",
            rt.valves
        );
    }
    let completed_status = state.gse.lock().unwrap().engine.status.clone();
    let completed_snapshot = serde_json::to_value(completed_status).unwrap();
    assert_eq!(
        completed_snapshot["valves"],
        serde_json::json!([false, false, false, false, false]),
        "completion snapshot must immediately reflect actual closed reports"
    );
    let completed_commands = sent.lock().unwrap().clone();
    {
        let mut rt = state.gse.lock().unwrap();
        rt.observe_mass(Some(target - target.signum() * 0.3));
    }
    tick(&state, true);
    pump_test_link(&state, &peer);
    assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Paused);
    assert_eq!(
        *sent.lock().unwrap(),
        completed_commands,
        "weight loss cannot auto-resume fill"
    );
}

#[tokio::test]
async fn disabling_mass_control_cancels_trim_without_changing_valves() {
    crate::mode_suite!(Hitl);
    let (state, sent, peer) = button_test_state().await;
    {
        let mut rt = state.gse.lock().unwrap();
        let (controller, _) =
            gse_sequence::fill_trim::Controller::start(rt.now(), 5., 200., &rt.engine.config)
                .unwrap();
        rt.fill_trim = Some(controller);
        rt.engine.status.phase = Phase::PauseSetup;
    }
    assert!(handle_command(
        &state,
        &TelemetryCommand::ToggleGroundStationControl
    ));
    {
        let rt = state.gse.lock().unwrap();
        assert!(!rt.ground_station_control);
        assert!(rt.fill_trim.is_none());
        assert_eq!(rt.engine.status.phase, Phase::Idle);
        assert!(rt.manual_control);
    }
    tick(&state, true);
    pump_test_link(&state, &peer);
    assert!(
        sent.lock().unwrap().is_empty(),
        "turning off must not retain vent pulses or force other outputs"
    );
}
#[tokio::test]
async fn button_rejections_are_visible_and_do_not_enqueue_valve_actions() {
    crate::mode_suite!(Hitl);
    for cmd in [TelemetryCommand::NitrogenTest, TelemetryCommand::StartFill] {
        let (state, sent, peer) = button_test_state().await;
        // The engine's own refusal: the fill mass limit's cell counts as watched.
        state
            .gse
            .lock()
            .unwrap()
            .mass_lock
            .assume_watched_for_test();
        state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .maximum_zero_offset_psi = None;
        assert!(handle_command(&state, &cmd));
        pump_test_link(&state, &peer);
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::Idle);
        assert!(rt.engine.status.message.contains("empty-tank PT offset"));
        drop(rt);
        for key in KEYS {
            assert!(state.get_pending_umbilical_valve_state(key).is_none());
        }
        assert!(sent.lock().unwrap().is_empty());
    }
}

#[test]
fn fill_nitrogen_and_self_test_commands_remain_registered_in_every_mode() {
    for (name, command, expected) in [
        ("StartFill", TelemetryCommand::StartFill, Action::StartFill),
        ("PauseFill", TelemetryCommand::PauseFill, Action::PauseFill),
        (
            "CancelFill",
            TelemetryCommand::CancelFill,
            Action::CancelFill,
        ),
        (
            "NitrogenTest",
            TelemetryCommand::NitrogenTest,
            Action::NitrogenTest,
        ),
        (
            "ValveSelfTest",
            TelemetryCommand::ValveSelfTest,
            Action::SelfTest,
        ),
    ] {
        assert!(ACTIONS.contains(&(name, expected)));
        assert_eq!(action(&command), Some(expected));
    }
}

#[test]
fn hitl_covers_all_prelaunch_states_but_never_flight_or_recovery() {
    for state in [
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::NitrousFill,
    ] {
        assert!(prelaunch_flight_state(state));
    }
    assert!(prelaunch_flight_state(FlightState::Armed));
    assert_eq!(
        prelaunch_flight_state(FlightState::Startup),
        crate::runtime_mode::is_hitl()
    );
    for state in [
        FlightState::Launch,
        FlightState::Ascent,
        FlightState::Coast,
        FlightState::Apogee,
        FlightState::Descent,
        FlightState::Reefing,
        FlightState::Landed,
        FlightState::Recovery,
        FlightState::Aborted,
    ] {
        assert!(!prelaunch_flight_state(state));
    }
    if crate::runtime_mode::is_hitl() {
        for (_, action) in ACTIONS {
            let rt = Runtime::default();
            assert!(!sequence_button_enabled(
                &rt.engine,
                action,
                rt.input(false, true)
            ));
        }
    }
}

#[test]
fn automatic_fill_defaults_on_and_rejects_stale_or_invalid_weight() {
    let mut rt = Runtime::default();
    assert!(rt.ground_station_control);
    assert!(rt.fresh_mass(0).is_none());
    rt.observe_mass(Some(f32::NAN));
    assert!(rt.mass.is_none());
    rt.mass = Some(Sample {
        value: 10.0,
        at_ms: 100,
    });
    assert!(rt.fresh_mass(2100).is_some());
    assert!(rt.fresh_mass(2101).is_none());
    assert!(rt.fresh_mass(99).is_none());
}

#[test]
fn button_availability_does_not_bypass_sequence_safety() {
    let mut rt = Runtime::default();
    let input = rt.input(true, true);
    for (_, action) in ACTIONS {
        if crate::runtime_mode::is_hitl() {
            assert_eq!(
                sequence_button_enabled(&rt.engine, action, input),
                action != Action::SelfTest
            );
        } else {
            assert_eq!(
                sequence_button_enabled(&rt.engine, action, input),
                rt.engine.allows(action, input)
            );
        }
    }
    let before = rt.engine.status.phase;
    assert!(
        rt.engine
            .request(Action::NitrogenTest, input)
            .unwrap_err()
            .contains("empty-tank PT offset")
    );
    assert_eq!(rt.engine.status.phase, before);
    rt.engine.config.dry_self_test_confirmed = true;
    if crate::runtime_mode::is_hitl() {
        assert!(sequence_button_enabled(&rt.engine, Action::SelfTest, input));
        rt.engine.status.self_test_locked = true;
        assert!(!sequence_button_enabled(
            &rt.engine,
            Action::SelfTest,
            input
        ));
        for (_, action) in ACTIONS {
            assert!(!sequence_button_enabled(
                &rt.engine,
                action,
                rt.input(true, false)
            ));
        }
    }
}
