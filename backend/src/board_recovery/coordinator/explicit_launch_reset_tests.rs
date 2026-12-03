use super::*;
#[tokio::test]
async fn launch_reset_is_explicit_and_pending_dispatch_stays_fenced() {
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Launch;
    assert!(!host_safe(&state));
    assert!(
        !host_action_allowed(&state, "reset_startup"),
        "no SDK router cannot prove drained ownership"
    );
    let endpoint = crate::telemetry_schema::endpoint("ACTUATOR_BOARD");
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            endpoint,
            |_| Ok(()),
        )]),
    ));
    state.topology_router.set(router.clone()).unwrap();
    assert!(host_action_allowed(&state, "reset_startup"));
    router
        .tx_queue(
            Packet::new(
                crate::telemetry_schema::data_type("ACTUATOR_COMMAND"),
                &[endpoint],
                "GS",
                100,
                Arc::from(&b"\x00"[..]),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(
        !host_action_allowed(&state, "reset_startup"),
        "actual SDK controller owner blocks Reset"
    );
    router.process_all_queues_with_timeout(0).unwrap();
    assert!(host_action_allowed(&state, "reset_startup"));
    for action in ["recover_abort", "resync", "reset_startup_all7", "unknown"] {
        assert!(!host_action_allowed(&state, action), "{action}");
    }
    // A Launch still waiting on its Valve Board must not hold the way out.
    state
        .launch_sequence_command_pending
        .store(true, Ordering::Release);
    assert!(host_action_allowed(&state, "reset_startup"));
    state
        .launch_sequence_command_pending
        .store(false, Ordering::Release);
    *state.state.lock().unwrap() = crate::types::FlightState::Armed;
    assert!(host_action_allowed(&state, "reset_startup"));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    assert!(host_action_allowed(&state, "reset_startup"));
}
/// Reset from Launch checks that the router has drained. A held SDK core
/// decides nothing, so Prepare and Confirm wait it out instead of refusing.
#[tokio::test]
async fn launch_reset_admission_waits_out_a_held_sdk_core() {
    let state = crate::state::tests::test_app_state().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Launch;
    let endpoint = crate::telemetry_schema::endpoint("ACTUATOR_BOARD");
    let (router, core) = crate::core_busy::hold::router(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(endpoint, |_| Ok(())),
    ]));
    state.topology_router.set(router).unwrap();
    assert_eq!(
        host_admission(&state, "reset_startup"),
        HostAdmission::Allowed
    );
    let held = core.hold();
    assert_eq!(
        host_admission(&state, "reset_startup"),
        HostAdmission::RouterBusy,
        "a held core is not a refusal"
    );
    assert_eq!(
        host_admission(&state, "recover_abort"),
        HostAdmission::Refused,
        "a real refusal never waits"
    );
    let release = held.release_after(Duration::from_millis(60));
    let admitted = crate::core_busy::retry(
        || match host_admission(&state, "reset_startup") {
            HostAdmission::RouterBusy => Err(()),
            admission => Ok(admission),
        },
        |_| true,
    )
    .await;
    release.join().unwrap();
    assert_eq!(admitted, Ok(HostAdmission::Allowed));
}
/// A test fire happens with the fill sequence holding Paused. Reset all
/// boards is the only Launch unlock, so it must stay available then, and
/// still refuse while a sequence is moving valves.
#[tokio::test]
async fn reset_after_fire_is_allowed_with_fill_paused_but_not_while_filling() {
    let state = crate::state::tests::test_app_state().await;
    let endpoint = crate::telemetry_schema::endpoint("ACTUATOR_BOARD");
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            endpoint,
            |_| Ok(()),
        )]),
    ));
    state.topology_router.set(router).unwrap();
    *state.state.lock().unwrap() = crate::types::FlightState::Launch;
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Paused;
    assert!(
        host_action_allowed(&state, "reset_startup"),
        "paused fill must not hold the reset after a fire"
    );
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    assert!(
        !host_action_allowed(&state, "reset_startup"),
        "a sequence moving valves still blocks the reset"
    );
}
