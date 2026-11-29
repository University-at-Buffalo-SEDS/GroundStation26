use super::*;
use sedsnet::router::RouterConfig;

/// A board's Unordered status report whose receipts are all lost runs out
/// of retries: the SDK drops it alone, with no error. The queue service
/// logs it and counts it by type for the network diagnostics.
#[test]
fn an_unordered_delivery_that_runs_out_of_retries_is_counted_by_type() {
    let _tuning = crate::network_delivery_tuning_for_test();
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("BOARD_STATE_STATUS");
    let station = Router::new(
        RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            |_| Ok(()),
        )])
        .with_sender("GS"),
    );
    let board = Router::new(RouterConfig::new([]).with_sender("PB"));
    let down: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let up: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let (d, u) = (down.clone(), up.clone());
    board.add_side_packed("radio", move |bytes: &[u8]| {
        d.lock().unwrap().push(bytes.to_vec());
        Ok(())
    });
    station.add_side_packed("radio", move |bytes: &[u8]| {
        u.lock().unwrap().push(bytes.to_vec());
        Ok(())
    });
    let mut service = RouterServiceForTest::default();
    let lossy = std::sync::atomic::AtomicBool::new(false);
    let pump = |service: &mut RouterServiceForTest| {
        service.pump(&board);
        let _ = station.process_all_queues_with_timeout(0);
        for frame in std::mem::take(&mut *down.lock().unwrap()) {
            let _ = station.rx_packed_from_side(&frame, 0);
        }
        for frame in std::mem::take(&mut *up.lock().unwrap()) {
            if !lossy.load(Ordering::SeqCst) {
                let _ = board.rx_packed_from_side(&frame, 0);
            }
        }
    };
    board.announce_discovery().unwrap();
    station.announce_discovery().unwrap();
    for _ in 0..50 {
        pump(&mut service);
        std::thread::sleep(Duration::from_millis(1));
    }
    let before = UNORDERED_EXHAUSTED
        .lock()
        .unwrap()
        .get("BOARD_STATE_STATUS")
        .copied()
        .unwrap_or(0);
    lossy.store(true, Ordering::SeqCst);
    let packet = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &board.sender(),
        crate::get_current_timestamp_ms(),
        Arc::from(vec![0u8; 40]),
    )
    .unwrap();
    board.tx_queue(packet).unwrap();
    let tuning = sedsnet::config::runtime_tuning_config();
    let span = Duration::from_millis(
        u64::from(tuning.reliable_retransmit_ms) * u64::from(tuning.reliable_max_retries + 3),
    );
    let start = std::time::Instant::now();
    let mut counted = before;
    while start.elapsed() < span && counted == before {
        pump(&mut service);
        counted = UNORDERED_EXHAUSTED
            .lock()
            .unwrap()
            .get("BOARD_STATE_STATUS")
            .copied()
            .unwrap_or(0);
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!(
        "UNORDERED_EXHAUSTED counts={} after={:?}",
        unordered_exhausted_counts(),
        start.elapsed()
    );
    assert_eq!(counted, before + 1, "counted once by type");
    assert_eq!(
        board
            .export_runtime_stats()
            .reliable
            .exhausted
            .end_to_end_unordered,
        1
    );
}
