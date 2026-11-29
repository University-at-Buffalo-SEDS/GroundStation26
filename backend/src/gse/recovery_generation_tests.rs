use super::*;
use std::sync::atomic::Ordering;

#[tokio::test]
async fn operator_claims_reject_old_tokens_and_runtime_replacement_cannot_rewind_generation() {
    let state = crate::state::tests::test_app_state().await;
    let first = automatic_generation(&state);
    let claim = claim_operator_dispatch(&state, first).unwrap();
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 1);
    drop(claim);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    state
        .automatic_generation
        .store(first + 1, Ordering::Release);
    *state.gse.lock().unwrap() = Runtime::default();
    assert_eq!(automatic_generation(&state), first + 1);
    assert!(claim_operator_dispatch(&state, first).is_none());
    assert!(claim_operator_dispatch(&state, first + 1).is_some());
    state
        .operator_dispatch_inflight
        .store(usize::MAX, Ordering::Release);
    assert!(claim_operator_dispatch(&state, first + 1).is_none());
    state.operator_dispatch_inflight.store(0, Ordering::Release);
    for command in [
        crate::types::TelemetryCommand::Postinit,
        crate::types::TelemetryCommand::Launch,
    ] {
        assert!(
            crate::telemetry_task::command_at_dispatch(
                &state,
                crate::types::TelemetryCommand::QueuedOperator {
                    launch_hold: None,
                    recovery_origin: None,
                    launch_revision: None,
                    plumbing_origin: None,
                    generation: first,
                    command: Box::new(command)
                }
            )
            .is_none()
        );
    }
}

#[tokio::test]
async fn launch_refuses_actual_sdk_controller_owners_before_journal_commit() {
    crate::mode_suite!(Normal, TestFire, Testing);
    use sedsnet::router::{EndpointHandler, Router, RouterConfig};
    for name in ["ABORT", "VALVE_COMMAND", "ACTUATOR_COMMAND"] {
        let state = crate::state::tests::test_app_state().await;
        qualified_launch_proofs_for_test(&state);
        let endpoint = crate::telemetry_schema::endpoint("ACTUATOR_BOARD");
        let router = Arc::new(Router::new(RouterConfig::new([
            EndpointHandler::new_packet_handler(endpoint, |_| Ok(())),
        ])));
        state.topology_router.set(router.clone()).unwrap();
        router
            .tx_queue(
                sedsnet::packet::Packet::new(
                    crate::telemetry_schema::data_type(name),
                    &[endpoint],
                    "GS",
                    100,
                    Arc::from(if name == "ABORT" {
                        &b"manual"[..]
                    } else {
                        &b"\x00"[..]
                    }),
                )
                .unwrap(),
            )
            .unwrap();
        assert!(
            controller_delivery_pending(&state),
            "{name} queue must own delivery"
        );
        let result = inhibit_automatic_actions_for_launch(&state);
        assert!(result.unwrap_err().contains("Controller command delivery"));
        if !crate::runtime_mode::is_hitl() {
            assert!(
                commit_fire_intent(&state)
                    .unwrap_err()
                    .contains("Controller command delivery")
            );
        }
        assert!(
            !state
                .launch_history
                .lock()
                .unwrap()
                .automatic_actions_inhibited()
        );
        router.process_all_queues_with_timeout(0).unwrap();
        assert!(
            !controller_delivery_pending(&state),
            "local delivery must retire {name}"
        );
        // Retirement removes this prerequisite; the existing independent
        // state/interlock policy still decides whether real Fire is legal.
        assert!(inhibit_automatic_actions_for_launch(&state).is_ok());
    }
}
