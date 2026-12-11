use super::*;
use sedsnet::router::{Router, RouterConfig};
#[tokio::test]
async fn active_fill_cannot_refill_control_capacity_after_manual_abort_sdk_refusal() {
    let state = crate::state::tests::test_app_state().await;
    let control = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    state.set_local_flight_state(FlightState::Idle);
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    let kind = crate::telemetry_schema::data_type("ACTUATOR_COMMAND");
    let mut saturated = false;
    for _ in 0..10000 {
        if crate::telemetry_task::queue_controller_command(
            &router,
            kind,
            &[ActuatorBoardCommands::NitrogenOpen as u8],
        )
        .is_err()
        {
            saturated = true;
            break;
        }
    }
    assert!(
        saturated,
        "actual SDK queue must reach bounded backpressure"
    );
    state.manual_abort_intent.request();
    let claim = state.manual_abort_intent.try_claim().unwrap();
    assert!(crate::telemetry_task::queue_priority_manual_abort_packet(&router).is_err());
    drop(claim);
    assert!(state.manual_abort_intent.pending_epoch().is_some());
    assert!(
        !state.abort_indicator_latched(),
        "retention is not observed/physical Abort confirmation"
    );
    // Test-only removal models a freed queue slot. Production does not
    // cancel/drop these accepted owners, nor falsely accept the Stop claim.
    router.clear_queues();
    assert!(
        queue_controller_with_stop_fence(
            &control,
            &router,
            kind,
            &[ActuatorBoardCommands::NitrogenOpen as u8]
        )
        .unwrap(),
        "the freed actual SDK capacity can admit the same opening without Stop"
    );
    router.clear_queues();
    apply(
        &state,
        Effects {
            valves: vec![(0, true), (3, true), (4, true)],
            ..Default::default()
        },
    );
    assert!(!router.has_pending_reliable_tx_type(kind));
    assert!(
        !router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type("VALVE_COMMAND"))
    );
    assert!(
        !queue_controller_with_stop_fence(
            &state,
            &router,
            kind,
            &[ActuatorBoardCommands::IgniterOn as u8]
        )
        .unwrap()
    );
    assert!(inhibit_automatic_actions_for_launch(&state).is_err());
    // Explicit abort-safe supply closes remain possible under Stop.
    assert!(
        queue_controller_with_stop_fence(
            &state,
            &router,
            kind,
            &[ActuatorBoardCommands::NitrogenClose as u8]
        )
        .unwrap()
    );
    assert!(router.has_pending_reliable_tx_type(kind));
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
#[tokio::test]
async fn declined_testing_model_never_falls_through_and_sticky_inhibit_survives_visual_idle() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "declined_testing_model_never_falls_through_and_sticky_inhibit_survives_visual_idle",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(Router::new(
        RouterConfig::new([crate::ignition_pair::fixture::handler(&state, |_| Ok(()))])
            .with_sender("GS"),
    ));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router).await;
    let ticket = inhibit_automatic_actions_for_launch(&state).unwrap();
    assert!(
        admit_simulated_launch(&state, ticket, || false)
            .unwrap_err()
            .contains("no physical fallback")
    );
    state.set_local_flight_state(FlightState::Idle);
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
    assert!(
        crate::telemetry_task::command_at_dispatch(
            &state,
            TelemetryCommand::AutomaticAbort {
                generation: automatic_generation(&state)
            }
        )
        .is_none()
    );
    assert!(inhibit_automatic_actions_for_launch(&state).is_err());
}
