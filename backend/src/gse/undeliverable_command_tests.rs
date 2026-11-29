use super::*;
use std::sync::Arc;
fn stalled_router() -> Arc<sedsnet::router::Router> {
    let router =
        sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]).with_sender("GS"));
    let opts = sedsnet::router::RouterSideOptions {
        reliable_enabled: true,
        ..Default::default()
    };
    let radio = router.add_side_packed_with_options(
        "rocket_comms",
        |_| Err(sedsnet::TelemetryError::Io("side tx busy")),
        opts,
    );
    let announce = sedsnet::discovery::build_discovery_announce(
        "FC",
        1,
        &[
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            crate::telemetry_schema::endpoint("ABORT"),
        ],
    )
    .unwrap();
    router.rx_from_side(&announce, radio).unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    router
        .tx_queue(
            sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                "GS",
                1,
                Arc::from(&b"SEDS_MANUAL_ABORT_V1:"[..]),
            )
            .unwrap(),
        )
        .unwrap();
    let _ = router.process_all_queues_with_timeout(0);
    Arc::new(router)
}
/// The bench fault: an ABORT to the AV bay that the starved radio never
/// delivers. aed4351 held Clear GSE abort (and the mode switch) on any
/// pending ABORT, forever. Now both wait while it is still in its normal
/// delivery window (5 s outstanding), then stop holding; a controller
/// frame on the umbilical still holds both; HITL clear never waits.
#[tokio::test]
async fn an_undeliverable_abort_stops_holding_clear_and_mode_switch_after_its_window() {
    crate::telemetry_schema::initialize().unwrap();
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Normal);
    let state = crate::state::tests::test_app_state().await;
    let router = stalled_router();
    state.topology_router.set(router.clone()).unwrap();
    let abort = crate::telemetry_schema::data_type("ABORT");
    assert!(router.has_pending_reliable_tx_type(abort));
    // Still within its delivery window: it holds the clear. Delivery never
    // holds a mode change, which sends no output command.
    assert_eq!(clear_blocked_by_abort_delivery(&state, &router), Ok(true));
    assert_eq!(mode_switch_block_reason(&state), None);
    // Outstanding past the window: neither holds, though the SDK still owns
    // it (the old rule, which refused for as long as it was pending).
    age_delivery_tracking_for_test(undeliverable_after() + std::time::Duration::from_millis(100));
    assert!(
        router.has_pending_reliable_tx_type(abort),
        "the old rule would still refuse"
    );
    assert_eq!(clear_blocked_by_abort_delivery(&state, &router), Ok(false));
    assert_eq!(mode_switch_block_reason(&state), None);
    // A controller frame still being written on the umbilical holds both.
    let bytes = sedsnet::wire_format::pack_packet(
        &sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("VALVE_COMMAND"),
            &[crate::telemetry_schema::endpoint("VALVE_BOARD")],
            "GS",
            3,
            Arc::from(&b"\x00"[..]),
        )
        .unwrap(),
    )
    .to_vec();
    let mut held = None;
    state
        .transport_tx_activity
        .try_enqueue_owned(true, bytes, |b| {
            held = Some(b);
            Ok(())
        })
        .unwrap();
    assert_eq!(clear_blocked_by_abort_delivery(&state, &router), Ok(true));
    assert_eq!(mode_switch_block_reason(&state), None);
    state.transport_tx_activity.complete_frame(&held.unwrap());
    // HITL Clear GSE abort never waits on delivery (unchanged).
    drop(_mode);
    let _hitl = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let fresh = stalled_router();
    assert!(
        !commands_still_in_delivery(&fresh, &[abort]).is_empty(),
        "a new ABORT is in its window"
    );
    assert_eq!(clear_blocked_by_abort_delivery(&state, &fresh), Ok(false));
    state.request_shutdown();
}
