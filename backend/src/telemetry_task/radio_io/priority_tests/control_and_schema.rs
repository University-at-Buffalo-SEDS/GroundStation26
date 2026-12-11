//! Receive dictionaries, managed variable updates, ACK floods and pending command retries.

use super::*;

#[test]
fn rf_receive_dictionary_retains_interleaved_control_flows() {
    use sedsnet::router::{EndpointHandler, RouterConfig, RouterSideOptions};
    crate::telemetry_schema::initialize().unwrap();
    fn run(capacity: usize) -> usize {
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = delivered.clone();
        let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
        let receiver = Router::new_with_clock(
            RouterConfig::new([EndpointHandler::new_packet_handler(
                endpoint,
                move |_: &Packet| {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )])
            .with_reliable_enabled(false),
            Box::new(|| 0),
        );
        let side = receiver.add_side_packed_with_options(
            "radio",
            |_| Ok(()),
            RouterSideOptions {
                header_template_enabled: true,
                max_side_transport_templates: capacity,
                ..Default::default()
            },
        );
        let frames = Arc::new(Mutex::new(Vec::new()));
        let output = frames.clone();
        let sender = Router::new_with_clock(RouterConfig::default(), Box::new(|| 0));
        sender.add_side_packed_with_options(
            "radio",
            move |bytes| {
                output.lock().unwrap().push(bytes.to_vec());
                Ok(())
            },
            RouterSideOptions {
                header_template_enabled: true,
                max_side_transport_templates: 16,
                // No discovery here: declare the link point to point so
                // header templates are used (SEDSnet 7).
                point_to_point: true,
                ..Default::default()
            },
        );
        for round in 0..2 {
            for flow in 0..8 {
                let packet = Packet::new(
                    crate::telemetry_schema::data_type("FUEL_FLOW"),
                    &[endpoint],
                    &format!("FLOW{flow}"),
                    round * 8 + flow,
                    Arc::from(12.0_f32.to_le_bytes()),
                )
                .unwrap()
                .with_nonce((round * 8 + flow + 1) as u16);
                sender.tx(packet).unwrap();
            }
            for frame in frames.lock().unwrap().drain(..) {
                receiver.rx_packed_from_side(&frame, side).unwrap();
            }
        }
        delivered.load(Ordering::SeqCst)
    }
    assert!(
        run(4) < 16,
        "old RF cache must reproduce silent compact frame loss"
    );
    assert_eq!(run(16), 16);
}
#[test]
fn radio_wire_order_survives_priority_bursts_and_failed_writes() {
    let mut backlog = WireBacklog::new(true);
    // A low-priority template followed by control/chunk traffic must not
    // be overtaken after its callback has accepted the encoded bytes.
    backlog.push(0, b"\x60template".to_vec(), false);
    backlog.push(255, b"\x61chunk".to_vec(), false);
    backlog.push(254, b"\x70compact".to_vec(), false);
    let (priority, first) = backlog.pop().unwrap();
    assert_eq!(first, b"\x60template");
    backlog.push(priority, first, true);
    backlog.push(255, b"\x60new".to_vec(), false);
    for expected in [
        b"\x60template".as_slice(),
        b"\x61chunk",
        b"\x70compact",
        b"\x60new",
    ] {
        assert_eq!(backlog.pop().unwrap().1, expected);
    }
    assert!(backlog.pop().is_none());
    let mut unpaced = WireBacklog::new(false);
    unpaced.push(0, vec![0], false);
    unpaced.push(200, vec![1], false);
    assert_eq!(unpaced.pop().unwrap().1, vec![1]);
}
#[test]
fn canonical_variable_update_bypasses_schema_backlog_without_reordering_templates() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
        "GS",
        123,
        Arc::from([1_u8]),
    )
    .unwrap();
    let control = serialize::pack_packet(&packet).to_vec();
    let mut backlog = WireBacklog::new(true);
    // At a conservative 25 ms/frame, 60 queued schema frames previously
    // delayed a one-byte state change by 1.5 seconds.
    let frames: Vec<_> = (0_u8..60)
        .map(|index| vec![b'S', b'D', b'T', 3, index])
        .collect();
    for frame in &frames {
        backlog.push(254, frame.clone(), false);
    }
    backlog.push(16, control.clone(), false);
    assert_eq!(backlog.pop(), Some((16, control.clone())));
    // A failed write must retry the complete canonical packet.
    backlog.push(16, control.clone(), true);
    assert_eq!(backlog.pop(), Some((16, control)));
    for expected in frames {
        assert_eq!(backlog.pop(), Some((254, expected)));
    }
    assert!(backlog.pop().is_none());
}
#[test]
fn actual_managed_variable_update_is_independent_of_queued_templates() {
    use sedsnet::router::{NetworkVariablePermissions, RouterConfig, RouterSideOptions};
    crate::telemetry_schema::initialize().unwrap();
    let source = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        Box::new(|| 0),
    ));
    let peer = Router::new_with_clock(RouterConfig::new([]).with_sender("RF"), Box::new(|| 0));
    let ty = crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW");
    source
        .enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    peer.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    let frames = Arc::new(Mutex::new(Vec::<(u8, Vec<u8>)>::new()));
    let captured = frames.clone();
    source.add_side_packed_with_priority_and_options(
        "radio",
        move |bytes, priority| {
            captured.lock().unwrap().push((priority, bytes.to_vec()));
            Ok(())
        },
        RouterSideOptions::default().with_small_packet_transport(1024),
    );
    let destination = source.clone();
    peer.add_side_packet("ground", move |packet| destination.rx_from_side(packet, 0));
    peer.announce_discovery().unwrap();
    peer.process_all_queues_with_timeout(0).unwrap();
    source.process_all_queues_with_timeout(0).unwrap();
    frames.lock().unwrap().clear();
    source
        .set_network_variable(
            Packet::new(
                ty,
                &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
                "GS",
                123,
                Arc::from([1_u8]),
            )
            .unwrap(),
        )
        .unwrap();
    source.process_all_queues_with_timeout(0).unwrap();
    let (priority, control) = frames
        .lock()
        .unwrap()
        .iter()
        .find(|(_, bytes)| {
            serialize::unpack_packet(bytes).is_ok_and(|packet| packet.data_type() == ty)
        })
        .cloned()
        .expect("Actual managed-variable update must be self-contained on the radio side");
    assert_eq!(
        priority,
        sedsnet::transport_priority(sedsnet::config::DataType::ManagedVariableValue)
    );
    let scheduled_priority = radio_transport_priority(priority, &control);
    assert_eq!(scheduled_priority, 255);
    // A full schema allowance cannot reject a small application update.
    let budget = TxQueueBudget::new(2048);
    let (tx, mut rx) = mpsc::unbounded_channel();
    // Opaque metadata bytes (0x64 is a reserved first byte, never an SDK
    // frame; zero bytes now decode as a SEDSnet 7 frame header).
    budget.try_send(&tx, 254, &[0x64; 2048]).unwrap();
    budget.try_send(&tx, priority, &control).unwrap();
    let (metadata_priority, metadata) = rx.try_recv().unwrap();
    let (app_priority, application) = rx.try_recv().unwrap();
    assert_eq!(app_priority, 255);
    budget.complete(app_priority, &application);
    budget.complete(metadata_priority, &metadata);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    let mut backlog = WireBacklog::new(true);
    backlog.push(254, b"\x61pending-schema".to_vec(), false);
    backlog.push(priority, control.clone(), false);
    assert_eq!(backlog.pop(), Some((scheduled_priority, control)));
    assert_eq!(backlog.pop().unwrap().1, b"\x61pending-schema");
}
#[test]
fn startup_route_backlog_cannot_delay_independent_managed_controls() {
    crate::telemetry_schema::initialize().unwrap();
    let route = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::DiscoveryAnnounce,
            &[sedsnet::config::DataEndpoint::TelemetryError],
            "GS",
            1,
            Arc::from([]),
        )
        .unwrap(),
    )
    .to_vec();
    let control = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
            "GS",
            2,
            Arc::from([1_u8]),
        )
        .unwrap(),
    )
    .to_vec();
    let budget = TxQueueBudget::new(route.len() * 4);
    let (tx, mut rx) = mpsc::unbounded_channel();
    for _ in 0..4 {
        budget.try_send(&tx, 255, &route).unwrap();
    }
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    budget.try_send(&tx, 254, &control).unwrap();
    while let Ok((priority, payload)) = rx.try_recv() {
        budget.complete(priority, &payload);
    }
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    let mut backlog = WireBacklog::new(true);
    for _ in 0..32 {
        backlog.push(255, route.clone(), false);
    }
    backlog.push(254, b"\x61schema-first".to_vec(), false);
    backlog.push(254, b"\x61schema-second".to_vec(), false);
    backlog.push(254, control.clone(), false);
    assert_eq!(backlog.pop(), Some((255, control)));
    // Accepted route updates are retained, and schema order is unchanged.
    assert_eq!(backlog.pop(), Some((255, route.clone())));
    assert_eq!(backlog.pop().unwrap().1, b"\x61schema-first");
    assert_eq!(backlog.pop(), Some((255, route.clone())));
    assert_eq!(backlog.pop().unwrap().1, b"\x61schema-second");
    for _ in 0..30 {
        assert_eq!(backlog.pop(), Some((255, route.clone())));
    }
    assert!(backlog.pop().is_none());
}
#[test]
fn ack_flood_yields_to_commands_as_well_as_both_metadata_streams() {
    let mut backlog = WireBacklog::new(true);
    backlog.push(254, b"\x61schema".to_vec(), false);
    for _ in 0..100 {
        backlog.push(255, vec![0; 128], false);
    }
    backlog.push(200, vec![42], false);
    let mut command_seen = false;
    let mut schema_seen = false;
    for _ in 0..(MAX_CONTROL_BYTES / 128 + 3) {
        let (priority, payload) = backlog.pop().unwrap();
        command_seen |= priority == 200 && payload == [42];
        schema_seen |= payload == b"\x61schema";
    }
    assert!(command_seen, "ACKs must not starve lower-priority commands");
    assert!(
        schema_seen,
        "independent controls must yield to the schema stream"
    );
}
#[test]
fn real_ack_backlog_preserves_command_admission_and_bounded_bidirectional_service() {
    crate::telemetry_schema::initialize().unwrap();
    let ep = crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER");
    let ack = serialize::pack_packet(
        &Packet::new(
            sedsnet::config::DataType::ReliableAck,
            &[ep],
            "GS",
            1,
            Arc::from(42_u64.to_le_bytes()),
        )
        .unwrap(),
    )
    .to_vec();
    let command = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[ep],
            "GS",
            2,
            Arc::from([1_u8]),
        )
        .unwrap(),
    )
    .to_vec();
    assert!(is_delivery_receipt(&ack));
    assert!(!is_delivery_receipt(&command));
    let budget = TxQueueBudget::new(2048);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut accepted = 0;
    while budget.try_send(&tx, 255, &ack).is_ok() {
        accepted += 1;
    }
    assert!(accepted > 0);
    budget
        .try_send(&tx, 254, &command)
        .expect("ACK backlog must leave command space");
    let mut backlog = WireBacklog::new(true);
    while let Ok((priority, bytes)) = rx.try_recv() {
        backlog.push(priority, bytes, false);
    }
    assert_eq!(backlog.pop(), Some((255, command.clone())));
    budget.complete(255, &command);
    let mut delivered = 0;
    while let Some((priority, bytes)) = backlog.pop() {
        assert_eq!(bytes, ack);
        budget.complete(priority, &bytes);
        delivered += 1;
    }
    assert_eq!(delivered, accepted);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);

    // Sustained commands must still yield to accepted ACKs and metadata.
    backlog.push(255, ack.clone(), false);
    backlog.push(254, b"\x61first".to_vec(), false);
    backlog.push(254, b"\x61second".to_vec(), false);
    let mut receipt_seen = false;
    let mut metadata = Vec::new();
    for _ in 0..(2 * MAX_CONTROL_BYTES / command.len() + 20) {
        backlog.push(254, command.clone(), false);
        let (_, bytes) = backlog.pop().unwrap();
        receipt_seen |= bytes == ack;
        if sedsnet::side_peek::is_side_transport_frame(&bytes) {
            metadata.push(bytes);
        }
        if receipt_seen && metadata.len() == 2 {
            break;
        }
    }
    assert!(receipt_seen);
    assert_eq!(metadata, [b"\x61first".to_vec(), b"\x61second".to_vec()]);
}
#[test]
fn continuous_canonical_controls_cannot_starve_the_stateful_stream() {
    let mut backlog = WireBacklog::new(true);
    backlog.push(254, b"\x61schema".to_vec(), false);
    for _ in 0..100 {
        backlog.push(16, vec![0; 128], false);
    }
    let mut controls = 0;
    loop {
        let (priority, _) = backlog.pop().unwrap();
        if priority == 254 {
            break;
        }
        controls += 1;
        assert!(controls <= MAX_CONTROL_BYTES / 128);
    }
    assert_eq!(controls, MAX_CONTROL_BYTES / 128);
}
#[test]
fn pending_command_retries_do_not_fill_the_uart_queue() {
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
    let first = command(1);
    let next = command(2);
    assert_ne!(
        first, next,
        "separate operator commands retain separate identities"
    );
    let budget = TxQueueBudget::new(2048);
    let activity = TransportTxActivity::default();
    let (tx, mut rx) = mpsc::unbounded_channel();
    activity
        .try_enqueue(|| budget.try_send(&tx, 16, &first))
        .unwrap();
    // A stalled UART must retain one copy instead of offloading every
    // 250ms SDK retry into a FIFO the modem cannot reprioritize.
    for _ in 0..18 {
        assert!(matches!(
            activity.try_enqueue(|| budget.try_send(&tx, 16, &first)),
            Err(sedsnet::TelemetryError::Io("side tx busy"))
        ));
    }
    let (priority, active) = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(budget.pending.load(Ordering::Acquire), first.len());
    assert_eq!(activity.pending.load(Ordering::Acquire), 1);
    // Queue pop and an active/failed physical write still own the copy.
    assert!(
        activity
            .try_enqueue(|| budget.try_send(&tx, 16, &first))
            .is_err()
    );
    activity
        .try_enqueue(|| budget.try_send(&tx, 16, &next))
        .unwrap();
    budget.complete(priority, &active);
    activity.complete();
    // A retry after physical completion remains available for a lost ACK.
    activity
        .try_enqueue(|| budget.try_send(&tx, 16, &first))
        .unwrap();
    let mut completed = Vec::new();
    while let Ok((priority, bytes)) = rx.try_recv() {
        completed.push(bytes.clone());
        budget.complete(priority, &bytes);
        activity.complete();
    }
    assert_eq!(completed, vec![next, first]);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    assert!(!activity.has_pending());
}
#[test]
fn pending_command_admission_is_atomic_and_closed_channel_releases_it() {
    crate::telemetry_schema::initialize().unwrap();
    let frame = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
            &[crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER")],
            "GS",
            1,
            Arc::from([1_u8]),
        )
        .unwrap(),
    )
    .to_vec();
    let budget = TxQueueBudget::new(2048);
    let (closed, receiver) = mpsc::unbounded_channel();
    drop(receiver);
    assert!(budget.try_send(&closed, 16, &frame).is_err());
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert!(budget.pending_commands.lock().unwrap().is_empty());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let accepted = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| budget.try_send(&tx, 16, &frame).is_ok()))
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|accepted| *accepted)
            .count()
    });
    assert_eq!(accepted, 1);
    let (priority, bytes) = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    budget.complete(priority, &bytes);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert!(budget.pending_commands.lock().unwrap().is_empty());
    // Stateful transport history retains every accepted frame, including
    // identical bytes. Its decoder ordering contract is unchanged.
    let sdt = include_bytes!("../../../test-fixtures/mode-background-captured-sdt.bin");
    for _ in 0..2 {
        budget.try_send(&tx, 254, sdt).unwrap();
    }
    for _ in 0..2 {
        let (priority, bytes) = rx.try_recv().unwrap();
        assert_eq!(bytes, sdt);
        budget.complete(priority, &bytes);
    }
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn sdk_retry_keeps_its_owner_while_the_original_uart_copy_is_pending() {
    use sedsnet::router::{RouterConfig, RouterSideOptions};
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW");
    let endpoint = crate::telemetry_schema::endpoint("AV_BAY_UNDERGLOW_OWNER");
    let time = Arc::new(std::sync::atomic::AtomicU64::new(1000));
    let tick = time.clone();
    let router = Router::new_with_clock(
        RouterConfig::default()
            .with_sender("GS")
            .with_reliable_enabled(true),
        Box::new(move || tick.load(Ordering::Acquire)),
    );
    let budget = Arc::new(TxQueueBudget::new(2048));
    let callback_budget = budget.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let side = router.add_side_packed_with_options(
        "radio",
        move |bytes| {
            if serialize::peek_frame_info(bytes).is_ok_and(|info| info.envelope.ty == ty) {
                callback_budget.try_send(&tx, 16, bytes)
            } else {
                Ok(())
            }
        },
        RouterSideOptions::default(),
    );
    router
        .rx_from_side(
            &sedsnet::discovery::build_discovery_announce("RF", 0, &[endpoint]).unwrap(),
            side,
        )
        .unwrap();
    let packet = Packet::new(ty, &[endpoint], "GS", 1000, Arc::from([1_u8])).unwrap();
    router.tx(packet.clone()).unwrap();
    for now in [2000, 3000, 4000] {
        time.store(now, Ordering::Release);
        router.process_tx_queue().unwrap();
    }
    let (priority, first) = rx.try_recv().expect("original command retained for UART");
    assert!(
        rx.try_recv().is_err(),
        "SDK retries must not accumulate UART copies"
    );
    assert_eq!(
        serialize::unpack_packet(&first).unwrap().packet_id(),
        packet.packet_id()
    );
    assert_eq!(
        router
            .export_runtime_stats()
            .reliable
            .end_to_end_pending_destination_count,
        1,
        "transport backpressure must not fabricate an owner receipt"
    );
    budget.complete(priority, &first);
    time.store(4001, Ordering::Release);
    router.process_tx_queue().unwrap();
    let (priority, retry) = rx
        .try_recv()
        .expect("SDK retry resumes after physical completion");
    assert_eq!(retry, first);
    budget.complete(priority, &retry);
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
}
#[test]
fn short_radio_lookahead_preserves_schema_prefix_and_separate_command_credit() {
    let budget = TxQueueBudget::new_radio(2048, 256);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let chunk_at = |index| crate::side_frame_test_support::chunk_of_len(0, index, 18, 192);
    let mut chunk = chunk_at(0);
    budget.try_send(&tx, 254, &chunk).unwrap();
    chunk = chunk_at(1);
    // The next chunk is parked (accepted, not yet handed to the writer).
    budget.try_send(&tx, 254, &chunk).unwrap();
    assert_eq!(budget.diagnostics()["parked_frames"], 1);
    chunk = chunk_at(2);
    budget.try_send(&tx, 254, &chunk).unwrap();
    assert_eq!(
        budget.diagnostics()["parked_frames"],
        2,
        "schema chunks are never shed"
    );
    // The same protected allowance survives a full ordinary lookahead.
    for id in 0..64 {
        let mut control = [0xff; 32];
        control[31] = id;
        budget.try_send(&tx, 255, &control).unwrap();
    }
    let (priority, prefix) = rx.try_recv().unwrap();
    assert_eq!(
        crate::side_frame_test_support::chunk_index(&prefix),
        Some(0)
    );
    budget.complete(priority, &prefix);
    // Completion moved the next parked chunk to the writer, in order.
    assert_eq!(budget.diagnostics()["parked_frames"], 1);
    assert_eq!(budget.pending_ordinary.load(Ordering::Acquire), 192);
    while let Ok((priority, bytes)) = rx.try_recv() {
        budget.complete(priority, &bytes);
    }
    assert_eq!(budget.pending.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_control.load(Ordering::Acquire), 0);
    assert_eq!(budget.pending_ordinary.load(Ordering::Acquire), 0);
}
#[test]
fn actual_sdk_schema_progresses_through_one_frame_radio_lookahead() {
    use sedsnet::router::{RouterConfig, RouterSideOptions};
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(std::sync::atomic::AtomicU64::new(1000));
    let clock = now.clone();
    let source = Router::new_with_clock(
        RouterConfig::default().with_sender("GS"),
        Box::new(move || clock.load(Ordering::Acquire)),
    );
    let budget = Arc::new(TxQueueBudget::new_radio(2048, 256));
    let callback = budget.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    source.add_side_packed_with_priority_and_options(
        "radio",
        move |bytes, priority| callback.try_send(&tx, priority, bytes),
        RouterSideOptions::default().with_small_packet_transport(192),
    );
    let startup = source.announce_discovery();
    let mut transfers = std::collections::BTreeMap::<u32, (u16, Vec<u16>)>::new();
    let mut completed = false;
    for step in 0..2000 {
        now.store(1000 + step, Ordering::Release);
        source.process_all_queues_with_timeout(0).unwrap();
        while let Ok((priority, bytes)) = rx.try_recv() {
            if bytes.starts_with(b"\x61") {
                let peeked = sedsnet::side_peek::side_chunk_unchecked(&bytes).unwrap();
                let (id, index, total) = (u32::from(peeked.transfer), peeked.index, peeked.total);
                assert_eq!(
                    crc32fast::hash(&bytes[..bytes.len() - 4]),
                    u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap())
                );
                let entry = transfers.entry(id).or_insert((total, Vec::new()));
                assert_eq!(entry.0, total);
                entry.1.push(index);
                completed |= total > 1 && entry.1 == (0..total).collect::<Vec<_>>();
            }
            budget.complete(priority, &bytes);
        }
        assert_eq!(budget.pending.load(Ordering::Acquire), 0);
        if completed {
            break;
        }
    }
    assert!(
        completed,
        "partial schema cursor stranded by backpressure; startup={startup:?}, transfers={transfers:?}"
    );
}
#[test]
fn igt_thrust_stream_waits_behind_abort_and_every_command() {
    // docs/integrated-ground-test.md 13.3: GT_THRUST is the lowest lane.
    crate::telemetry_schema::initialize().unwrap();
    let pack = |ty: &str, endpoint: &str, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(ty),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                123,
                Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let thrust: Vec<_> = (0_u8..8)
        .map(|i| pack("GT_THRUST", "FLIGHT_CONTROLLER", &[i; 46]))
        .collect();
    let abort = pack("ABORT", "ABORT", b"operator");
    let command = pack("FLIGHT_COMMAND", "FLIGHT_CONTROLLER", &[1]);
    for frame in &thrust {
        assert_eq!(radio_lane_priority(0, frame), 0);
        assert!(!urgent_control(frame) && !is_abort_frame(frame));
        assert!(!is_command_payload(frame));
    }
    let mut backlog = WireBacklog::new(true);
    for frame in &thrust {
        backlog.push(radio_lane_priority(0, frame), frame.clone(), false);
    }
    backlog.push(radio_lane_priority(200, &command), command.clone(), false);
    backlog.push(radio_lane_priority(0, &abort), abort.clone(), false);
    assert_eq!(backlog.pop().map(|f| f.1), Some(abort));
    assert_eq!(backlog.pop().map(|f| f.1), Some(command));
    for frame in thrust {
        assert_eq!(backlog.pop().map(|f| f.1), Some(frame));
    }
}
