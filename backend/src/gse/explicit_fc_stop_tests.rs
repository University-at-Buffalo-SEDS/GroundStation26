use super::*;
#[tokio::test]
async fn retained_stop_admits_no_flight_computer_command_through_actual_sdk() {
    use sedsnet::router::{Router, RouterConfig};
    let state = crate::state::tests::test_app_state().await;
    state.manual_abort_intent.request();
    state.set_abort_indicator_latched(true);
    let router = Arc::new(Router::new(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = sent.clone();
    router.add_side_packet("synthetic-flight-control", move |packet| {
        if packet.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
            capture.lock().unwrap().push(packet.payload().to_vec());
        }
        Ok(())
    });
    let kind = crate::telemetry_schema::data_type("FLIGHT_COMMAND");
    // Every byte, the retired Evaluation Abort (16) included, and the
    // high bit, which is no FC provenance tag.
    for byte in 0u8..=0xff {
        assert!(!abort_safe_control(kind.clone(), &[byte]), "byte {byte}");
    }
    for forbidden in [1u8, 12, 13, 16, 17, 33, 0x90] {
        assert!(
            !queue_controller_with_stop_fence(&state, &router, kind.clone(), &[forbidden]).unwrap()
        );
    }
    router.process_all_queues_with_timeout(0).unwrap();
    assert!(sent.lock().unwrap().is_empty());
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
