//! Radio budget charging, schema bursts, Abort priority, parking and refusals.

use super::*;

#[test]
fn radio_budget_stays_charged_until_write_completion() {
    crate::telemetry_schema::initialize().unwrap();
    let command = |stamp| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
                &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
                "GS",
                stamp,
                Arc::from([1_u8]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let frame = command(1);
    let second = command(2);
    let size = frame.len();
    let total = frame.len() + second.len();
    let budget = TxQueueBudget::new(total);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 255, &second).unwrap();
    budget.try_send(&tx, 255, &frame).unwrap();
    let (priority, first) = rx.try_recv().unwrap();
    assert!(matches!(
        budget.try_send(&tx, 0, &[2]),
        Err(sedsnet::TelemetryError::Io("side tx busy"))
    ));
    // Moving to a worker backlog or retrying a failed write frees nothing.
    assert_eq!(budget.pending.load(Ordering::Acquire), total);
    budget.complete(priority, &first);
    budget.try_send(&tx, 0, &[2]).unwrap();
    assert_eq!(budget.pending.load(Ordering::Acquire), size + 1);
}
#[test]
fn radio_backpressure_retains_update_until_transport_drains() {
    use sedsnet::config::{
        register_data_type_with_description, register_endpoint_with_description,
    };
    use sedsnet::{MessageClass, MessageDataType, MessageElement, ReliableMode};
    let endpoint =
        register_endpoint_with_description("RADIO_BACKPRESSURE_SINK", "", false).unwrap();
    let ty = register_data_type_with_description(
        "RADIO_BACKPRESSURE_VALUE",
        "",
        MessageElement::Static(2, MessageDataType::UInt8, MessageClass::Data),
        &[endpoint],
        ReliableMode::None,
        200,
    )
    .unwrap();
    use sedsnet::router::{RouterConfig, RouterSideOptions};
    let budget = Arc::new(TxQueueBudget::new(2048));
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 0, &[0; 2048]).unwrap();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let tick = clock.clone();
    let router = Router::new_with_clock(
        RouterConfig::default(),
        Box::new(move || tick.load(Ordering::Acquire)),
    );
    let callback_budget = budget.clone();
    let side = router.add_side_packed_with_options(
        "busy",
        // Exercise ordinary best-effort backpressure here; actual managed
        // updates have their protected reserve checked above.
        move |frame| callback_budget.try_send(&tx, 0, frame),
        RouterSideOptions::default(),
    );
    // Discovery snapshots are regenerable/coalesced control state. Use an
    // application frame to verify the transport's accepted-update contract.
    router
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce(
                "RADIO_BACKPRESSURE_PEER",
                0,
                &[endpoint],
            )
            .unwrap(),
            side,
        )
        .unwrap();
    let packet = Packet::new(ty, &[endpoint], "GS", 1, Arc::from([10u8, 11u8])).unwrap();
    router.tx(packet.clone()).unwrap();
    let (priority, filler) = rx.try_recv().unwrap();
    assert_eq!(filler.len(), 2048);
    assert!(rx.try_recv().is_err());
    budget.complete(priority, &filler);
    // Temporary refusals retry on the next millisecond instead of spinning
    // repeatedly on a transport that has just reported itself full.
    clock.store(1, Ordering::Release);
    router.process_tx_queue().unwrap();
    let mut found = false;
    while let Ok((priority, bytes)) = rx.try_recv() {
        budget.complete(priority, &bytes);
        if let Ok(decoded) = serialize::unpack_packet(&bytes) {
            // Sender names may resolve to a numeric address until discovery.
            // The wire receipt identity must survive that normalization.
            found |= decoded.packet_id() == packet.packet_id()
                && decoded.data_type() == packet.data_type()
                && decoded.payload() == packet.payload();
        }
    }
    assert!(
        found,
        "accepted update must survive temporary transport saturation"
    );
}
#[test]
fn schema_burst_cannot_consume_ack_and_command_allowance() {
    let budget = TxQueueBudget::new(2048);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for index in 0u16..8 {
        let chunk = crate::side_frame_test_support::chunk_of_len(0, index, 8, 1024);
        budget.try_send(&tx, 254, &chunk).unwrap();
    }
    assert!(budget.try_send(&tx, 0, &[0; 32]).is_err());
    budget.try_send(&tx, 255, &[1; 32]).unwrap();
    budget.try_send(&tx, 245, &[2; 32]).unwrap();
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 64);
    assert!(budget.try_send(&tx, 255, &[0; 2048]).is_err());
    while let Ok((priority, payload)) = rx.try_recv() {
        budget.complete(priority, &payload);
    }
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    drop(rx);
    assert!(budget.try_send(&tx, 255, &[0; 32]).is_err());
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
}
#[test]
fn short_schema_chunks_keep_the_existing_byte_budget() {
    let budget = TxQueueBudget::new(2048);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for index in 0u16..200 {
        let chunk = crate::side_frame_test_support::chunk_of_len(0, index, 200, 256);
        budget.try_send(&tx, 254, &chunk).unwrap();
    }
    budget.try_send(&tx, 255, &[1; 32]).unwrap();
    assert_eq!(budget.pending.load(Ordering::Acquire), 51_232);
    while let Ok((priority, payload)) = rx.try_recv() {
        budget.complete(priority, &payload);
    }
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn radio_budget_finishes_a_schema_larger_than_the_queue_target() {
    use sedsnet::config::{DataEndpoint, DataType};
    use sedsnet::router::{RouterConfig, RouterSideOptions};
    let budget = Arc::new(TxQueueBudget::new(2048));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let router = Router::new_with_clock(RouterConfig::default(), Box::new(|| 0));
    let callback_budget = budget.clone();
    let callback_tx = tx.clone();
    router.add_side_packed_with_options(
        "test_uart",
        move |frame| callback_budget.try_send(&callback_tx, 254, frame),
        RouterSideOptions {
            max_frame_bytes: 1024,
            ..Default::default()
        },
    );
    let mut seed = 123u32;
    let body: Vec<u8> = (0..3600)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let packet = Packet::new(
        DataType::DiscoverySchema,
        &[DataEndpoint::Discovery],
        "GS",
        1,
        Arc::from(body),
    )
    .unwrap();
    router.tx(packet).unwrap();
    assert!(budget.pending.load(Ordering::Acquire) > 3600);
    assert!(budget.try_send(&tx, 0, &[0; 100]).is_err());
    let mut frames = 0;
    while let Ok((priority, payload)) = rx.try_recv() {
        budget.complete(priority, &payload);
        frames += 1;
    }
    assert_eq!(frames, 4);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn manual_abort_is_not_starved_by_ordinary_traffic_or_a_large_frame_reservation() {
    crate::telemetry_schema::initialize().unwrap();
    let abort = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("ABORT"),
            &[crate::telemetry_schema::endpoint("ABORT")],
            "GS",
            123,
            Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
        )
        .unwrap(),
    )
    .to_vec();
    let budget = TxQueueBudget::new_radio_unparked(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Ordinary traffic fills most of the allowance and a schema chunk is
    // now waiting for its room: every later ordinary frame is refused.
    budget.try_send(&tx, 0, &[1; 100]).unwrap();
    assert!(budget.try_send(&tx, 0, &[2; 192]).is_err());
    assert!(budget.try_send(&tx, 0, &[3; 40]).is_err());
    // The schema-priority-0 Abort is still admitted, at the top priority.
    budget.try_send(&tx, 0, &abort).unwrap();
    let mut written = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        written.push(frame);
    }
    assert!(
        written.iter().any(|(p, f)| *p == 255 && *f == abort),
        "Abort reaches the writer first-class"
    );
    assert!(!is_abort_frame(&[1; 100]));
}
#[test]
fn large_ordinary_frame_is_not_starved_by_a_stream_of_small_frames() {
    let budget = TxQueueBudget::new_radio_unparked(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Small frames keep the ordinary allowance partly full.
    budget.try_send(&tx, 0, &[1; 100]).unwrap();
    // A 192-byte schema chunk does not fit next to them...
    assert!(budget.try_send(&tx, 0, &[2; 192]).is_err());
    // ...and from now on small frames may not take the room it needs.
    assert!(budget.try_send(&tx, 0, &[3; 60]).is_err());
    assert_eq!(
        budget.diagnostics()["refusals"]["large_frame_reservation"],
        1
    );
    let (priority, payload) = rx.try_recv().unwrap();
    budget.complete(priority, &payload);
    // Small frames may still use what the large frame leaves free...
    budget.try_send(&tx, 0, &[3; 60]).unwrap();
    assert!(budget.try_send(&tx, 0, &[3; 60]).is_err(), "never its room");
    budget.try_send(&tx, 0, &[2; 192]).unwrap();
    for expected in [60, 192] {
        let (p, f) = rx.try_recv().unwrap();
        assert_eq!(f.len(), expected);
        budget.complete(p, &f);
    }
    assert!(
        budget.large_waiter.lock().unwrap().is_none(),
        "released once admitted"
    );
    // A small discovery announcement also holds its turn: equal-or-larger
    // ordinary frames cannot keep jumping ahead of it.
    use sedsnet::config::{DataEndpoint, DataType};
    let announce = serialize::pack_packet(
        &Packet::new(
            DataType::DiscoveryAddress,
            &[DataEndpoint::Discovery],
            "GS",
            1,
            Arc::from(vec![9u8; 40]),
        )
        .unwrap(),
    )
    .to_vec();
    assert!(must_not_starve(&announce));
    let filler = vec![4u8; 256 - announce.len() + 1];
    budget.try_send(&tx, 0, &filler).unwrap();
    assert!(budget.try_send(&tx, 0, &announce).is_err());
    let (p, f) = rx.try_recv().unwrap();
    budget.complete(p, &f);
    assert!(
        budget
            .try_send(&tx, 0, &vec![5u8; 256 - announce.len() + 1])
            .is_err(),
        "cannot jump the announcement"
    );
    budget.try_send(&tx, 0, &announce).unwrap();
}
/// The router re-encodes a refused frame on every offer, so its retry
/// never had the bytes of the frame that took the reservation. On
/// a511984 the retry was refused for the reservation held for its own
/// earlier encoding, and so was every other ordinary frame, until 256
/// refusals or 1 s later; then the next encoding took a new reservation.
#[test]
fn re_encoded_retry_takes_its_own_reservation() {
    use sedsnet::config::{DataEndpoint, DataType};
    let address = |stamp: u64, fill: u8| {
        serialize::pack_packet(
            &Packet::new(
                DataType::DiscoveryAddress,
                &[DataEndpoint::Discovery],
                "GS",
                stamp,
                Arc::from(vec![fill; 60]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let budget = TxQueueBudget::new_radio_unparked(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 0, &[1; 200]).unwrap();
    let first = address(1, 7);
    assert!(budget.try_send(&tx, 255, &first).is_err(), "no room yet");
    let (p, f) = rx.try_recv().unwrap();
    budget.complete(p, &f);
    // Room exists; the router now offers a fresh encoding of the frame.
    let retry = address(2, 8);
    assert_ne!(first, retry);
    budget
        .try_send(&tx, 255, &retry)
        .expect("the re-encoded retry takes the held room");
    // With the reservation released, small frames flow again at once.
    budget.try_send(&tx, 0, &[3; 40]).unwrap();
    assert_eq!(
        budget.diagnostics()["refusals"]["large_frame_reservation"],
        0
    );
}
pub(super) fn sdt_wrapped(frame: &[u8], template: u8) -> Vec<u8> {
    let mut body = vec![template];
    body.extend_from_slice(frame);
    crate::side_frame_test_support::side_frame(1, &body)
}
/// Time sync and receipts wrapped by the side transport are opaque to a
/// plain frame peek. On a511984 a compact TIME_SYNC_ANNOUNCE was refused
/// for a large-frame reservation like telemetry (live: 0 announces per
/// minute on the radio against 30 on the umbilical).
#[test]
fn compact_time_sync_and_receipts_are_never_held_for_a_reservation() {
    use sedsnet::config::{DataEndpoint, DataType};
    crate::telemetry_schema::initialize().unwrap();
    let announce = serialize::pack_packet(
        &Packet::new(
            DataType::TimeSyncAnnounce,
            &[DataEndpoint::TimeSync],
            "GS",
            5,
            Arc::from(vec![0u8; 16]),
        )
        .unwrap(),
    )
    .to_vec();
    let announce = sdt_wrapped(&announce, 3);
    let budget = TxQueueBudget::new_radio_unparked(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 0, &[1; 100]).unwrap();
    // A schema chunk waits for its room: ordinary frames must leave it.
    // Opaque ordinary frames (0x64/0x65 are reserved first bytes).
    assert!(budget.try_send(&tx, 254, &[0x64; 192]).is_err());
    assert!(budget.try_send(&tx, 254, &[0x65; 40]).is_err());
    budget
        .try_send(&tx, 254, &announce)
        .expect("time sync is not held for the chunk");
    // Its accepted template now identifies the compact references too.
    let reference = crate::side_frame_test_support::side_frame(2, &[0, 3, 1, 2, 3]);
    budget
        .try_send(&tx, 254, &reference)
        .expect("a compact reference to time sync is protected");
    assert!(rx.try_recv().is_ok());
}
/// A sender retransmits an unacknowledged message every 200-250 ms and
/// each copy is acknowledged again. A receipt identical to one still
/// waiting for the writer is redundant and is not queued twice.
#[test]
fn identical_waiting_receipt_is_coalesced() {
    use sedsnet::config::{DataEndpoint, DataType};
    let ack = |stamp| {
        serialize::pack_packet(
            &Packet::new(
                DataType::ReliableAck,
                &[DataEndpoint::TelemetryError],
                "GS",
                stamp,
                Arc::from(9u64.to_le_bytes()),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 255, &ack(1)).unwrap();
    budget.try_send(&tx, 255, &ack(2)).unwrap();
    let (p, f) = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err(), "the copy was not queued");
    assert_eq!(budget.diagnostics()["coalesced_receipts"], 1);
    budget.complete(p, &f);
    // Once written, a later receipt for the same message goes out again.
    budget.try_send(&tx, 255, &ack(3)).unwrap();
    assert!(rx.try_recv().is_ok());
}
/// While the writer is full, the next frames are parked once instead of
/// being refused (and re-offered by the router) on every pass, and they
/// reach the writer in order as it drains. Only the newest best-effort
/// telemetry frame of a stream waits; frames that carry state never shed.
#[test]
fn full_writer_parks_frames_in_order_and_sheds_only_stale_telemetry() {
    crate::telemetry_schema::initialize().unwrap();
    let gps = |stamp: u64| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("GPS_DATA"),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                "GS",
                stamp,
                Arc::from([0u8; 12]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 0, &[1; 200]).unwrap();
    budget.try_send(&tx, 0, &[2; 100]).unwrap();
    budget.try_send(&tx, 0, &[3; 100]).unwrap();
    assert_eq!(budget.diagnostics()["parked_frames"], 2);
    // Best-effort telemetry beyond about a second of airtime is shed,
    // oldest first; the opaque frames above are kept.
    for stamp in 0..200 {
        budget.try_send(&tx, 0, &gps(stamp)).unwrap();
    }
    let d = budget.diagnostics();
    assert!(d["parked_bytes"].as_u64().unwrap() <= 400, "{d}");
    assert!(d["shed_frames"].as_u64().unwrap() > 150, "{d}");
    let (p, f) = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    budget.complete(p, &f);
    let mut order = Vec::new();
    while let Ok((p, f)) = rx.try_recv() {
        order.push(f.clone());
        budget.complete(p, &f);
    }
    assert_eq!(order[0][0], 2);
    assert_eq!(order[1][0], 3);
    let newest = serialize::unpack_packet(order.last().unwrap()).unwrap();
    assert_eq!(
        newest.timestamp(),
        199,
        "the freshest telemetry is what remains"
    );
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn managed_variable_requests_are_rate_limited_on_the_radio_only() {
    use sedsnet::config::{DataEndpoint, DataType};
    let request = |n: u8| {
        let packet = Packet::new(
            DataType::ManagedVariableRequest,
            &[DataEndpoint::Discovery],
            "GS",
            u64::from(n),
            Arc::from(vec![n; 4]),
        )
        .unwrap();
        serialize::pack_packet(&packet).to_vec()
    };
    assert!(is_managed_variable_request(&request(0)));
    let radio = TxQueueBudget::new_radio(2048, 2048);
    let (tx, mut rx) = mpsc::unbounded_channel();
    // An idle radio always takes a request.
    for n in 0..8 {
        radio.try_send(&tx, 0, &request(n)).unwrap();
        let (p, f) = rx.try_recv().unwrap();
        radio.complete(p, &f);
    }
    // Under load (one other frame in flight) requests get at most 4 of 16.
    radio.try_send(&tx, 0, &[1; 40]).unwrap();
    let mut sent = 0;
    for n in 0..20 {
        if radio.try_send(&tx, 0, &request(n)).is_ok() {
            sent += 1;
        }
    }
    assert_eq!(
        sent, 0,
        "the last 16 admissions are already mostly requests"
    );
    for _ in 0..16 {
        radio.try_send(&tx, 0, &[2; 40]).unwrap();
        let (p, f) = rx.try_recv().unwrap();
        radio.complete(p, &f);
    }
    for n in 0..20 {
        if radio.try_send(&tx, 0, &request(n)).is_ok() {
            sent += 1;
        }
    }
    assert_eq!(
        sent, MANAGED_REQUEST_SHARE_OF_16 as usize,
        "bounded share; the router keeps the rest"
    );
    assert!(
        radio.diagnostics()["refusals"]["managed_request_rate"]
            .as_u64()
            .unwrap()
            >= 20
    );
    // The wired link is unaffected.
    let wired = TxQueueBudget::new(2048);
    wired.try_send(&tx, 0, &[1; 40]).unwrap();
    for n in 0..20 {
        wired.try_send(&tx, 0, &request(n)).unwrap();
    }
}
#[test]
fn radio_refusals_are_counted_by_reason_and_never_reach_the_writer() {
    let budget = TxQueueBudget::new_radio_unparked(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    budget.try_send(&tx, 0, &[1; 200]).unwrap();
    for _ in 0..3 {
        assert!(budget.try_send(&tx, 0, &[2; 100]).is_err());
    }
    let d = budget.diagnostics();
    assert_eq!(d["refusals"]["ordinary_budget"], 3);
    assert_eq!(d["pending_ordinary_bytes"], 200);
    assert_eq!(d["ordinary_limit_bytes"], 256);
    let (priority, payload) = rx.try_recv().unwrap();
    assert!(
        rx.try_recv().is_err(),
        "refused frames are never queued for the UART"
    );
    budget.complete(priority, &payload);
    budget.try_send(&tx, 0, &[2; 100]).unwrap();
    assert_eq!(budget.diagnostics()["refusals"]["ordinary_budget"], 3);
}
#[test]
fn radio_budget_rejects_oversize_and_rolls_back_closed_channel() {
    let budget = TxQueueBudget::new(2048);
    let (tx, rx) = mpsc::unbounded_channel();
    assert!(budget.try_send(&tx, 0, &[0; 2049]).is_err());
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    drop(rx);
    assert!(budget.try_send(&tx, 0, &[0; 128]).is_err());
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn control_flood_cannot_starve_queued_commands() {
    let mut backlog = PriorityBacklog::new();
    let mut streak = 0;
    backlog_push(&mut backlog, 0, vec![42], false);
    for _ in 0..MAX_CONTROL_BYTES / 128 {
        backlog_push(&mut backlog, 254, vec![1; 128], false);
        backlog_push(&mut backlog, 255, vec![2; 128], false);
        assert_eq!(backlog_pop(&mut backlog, &mut streak).unwrap().0, 255);
    }
    backlog_push(&mut backlog, 255, vec![3], false);
    assert_eq!(backlog_pop(&mut backlog, &mut streak), Some((0, vec![42])));
    assert_eq!(backlog_pop(&mut backlog, &mut streak).unwrap().0, 255);
}
#[test]
fn one_large_control_frame_yields_to_waiting_command() {
    let mut backlog = PriorityBacklog::new();
    let mut bytes = 0;
    backlog_push(&mut backlog, 0, vec![42], false);
    backlog_push(&mut backlog, 254, vec![1; 1024], false);
    backlog_push(&mut backlog, 254, vec![2; 1024], false);
    assert_eq!(backlog_pop(&mut backlog, &mut bytes).unwrap().0, 254);
    assert_eq!(backlog_pop(&mut backlog, &mut bytes), Some((0, vec![42])));
}
#[test]
fn priority_backlog_preserves_fifo_within_each_band() {
    let mut backlog = PriorityBacklog::new();
    let mut control_bytes = 0;
    backlog.entry(5).or_default().extend([vec![1], vec![2]]);
    backlog.entry(255).or_default().push_back(vec![3]);
    backlog.entry(254).or_default().push_back(vec![4]);

    assert_eq!(
        backlog_pop(&mut backlog, &mut control_bytes),
        Some((255, vec![3]))
    );
    assert_eq!(
        backlog_pop(&mut backlog, &mut control_bytes),
        Some((254, vec![4]))
    );
    assert_eq!(
        backlog_pop(&mut backlog, &mut control_bytes),
        Some((5, vec![1]))
    );
    assert_eq!(
        backlog_pop(&mut backlog, &mut control_bytes),
        Some((5, vec![2]))
    );
    assert_eq!(backlog_pop(&mut backlog, &mut control_bytes), None);
}
