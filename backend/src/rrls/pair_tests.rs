use super::*;
use sedsnet::{packet::Packet, wire_format as serialize};
use std::sync::Arc;

fn control(receipt: bool, value: u64) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    let ty = if receipt {
        sedsnet::config::DataType::ReliableAck
    } else {
        crate::telemetry_schema::data_type("FLIGHT_COMMAND")
    };
    let payload: Arc<[u8]> = if receipt {
        Arc::from(value.to_le_bytes())
    } else {
        Arc::from([1u8])
    };
    serialize::pack_packet(
        &Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            value,
            payload,
        )
        .unwrap(),
    )
    .to_vec()
}
fn enqueue(mesh: &mut Mesh, bytes: &[u8], now: u64) {
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(DOWN_DATA, bytes),
        },
        254,
        now,
    );
}
#[test]
fn receipt_can_pass_only_replayed_controls_without_changing_ownership_or_age() {
    let first = control(false, 10);
    let second = control(false, 11);
    let receipt = control(true, 12);
    let ids = [&first, &second].map(|p| {
        crate::comms::radio_batch_control_contract(254, p)
            .unwrap()
            .0
    });
    let mut mesh = Mesh::new(Role::Rrls, 2);
    enqueue(&mut mesh, &first, 10);
    enqueue(&mut mesh, &second, 11);
    enqueue(&mut mesh, &receipt, 12);
    let bytes = mesh.bytes;
    mesh.prioritize_receipt_over_replays(|id| ids.contains(&id));
    assert_eq!(mesh.bytes, bytes);
    assert_eq!(mesh.dropped, 0);
    assert_eq!(mesh.forwarded, 0);
    assert_eq!(
        mesh.queue.iter().map(|q| q.at).collect::<Vec<_>>(),
        [12, 10, 11]
    );
    let tx = mesh.begin_bounded_transmission(12, 0, true, 1).unwrap();
    assert_eq!(decode(&tx.frame().bytes).unwrap().1, receipt);
    mesh.finish_bounded_transmission(tx, false);
    assert_eq!(mesh.bytes, bytes);
    assert_eq!(mesh.queue.len(), 3);
}
#[test]
fn receipt_retry_preference_preserves_fresh_controls_and_metadata_barriers() {
    let retry = control(false, 10);
    let id = crate::comms::radio_batch_control_contract(254, &retry)
        .unwrap()
        .0;
    let gps = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("GPS_DATA"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            22,
            Arc::from([0u8; 12]),
        )
        .unwrap(),
    )
    .to_vec();
    for blocker in [
        encode(DOWN_DATA, &control(false, 11)),
        encode(READY, &[0; 8]),
        encode(DOWN_DATA, b"\x61opaque"),
        encode(DOWN_DATA, &gps),
    ] {
        let mut mesh = Mesh::new(Role::Rrls, 2);
        enqueue(&mut mesh, &retry, 10);
        mesh.enqueue(
            Outgoing {
                command: true,
                bytes: blocker.clone(),
            },
            254,
            11,
        );
        enqueue(&mut mesh, &control(true, 12), 12);
        let before = mesh
            .queue
            .iter()
            .map(|q| (q.frame.bytes.clone(), q.at, q.priority))
            .collect::<Vec<_>>();
        mesh.prioritize_receipt_over_replays(|candidate| candidate == id);
        assert_eq!(
            mesh.queue
                .iter()
                .map(|q| (q.frame.bytes.clone(), q.at, q.priority))
                .collect::<Vec<_>>(),
            before
        );
    }
}

#[test]
fn bounded_pair_retains_two_owners_bytes_and_stats_through_refusal() {
    let a = control(true, 10);
    let b = control(true, 11);
    let mut mesh = Mesh::new(Role::Rrls, 2);
    enqueue(&mut mesh, &a, 0);
    enqueue(&mut mesh, &b, 0);
    let bytes = mesh.bytes;
    let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
    assert!(tx.follower_frame().is_some());
    assert_eq!(mesh.active_frame_count, 2);
    assert_eq!(mesh.bytes, bytes);
    assert_eq!(mesh.forwarded, 0);
    assert!(mesh.begin_transmission(0).is_none());
    mesh.finish_bounded_transmission(tx, false);
    assert_eq!(mesh.active_frame_count, 0);
    assert_eq!(mesh.bytes, bytes);
    let tx = mesh.begin_bounded_transmission(1, 0, false, 2).unwrap();
    assert_eq!(decode(&tx.frame().bytes).unwrap().1, a);
    assert_eq!(decode(&tx.follower_frame().unwrap().bytes).unwrap().1, b);
    let (first, second) = mesh.finish_bounded_transmission(tx, true).unwrap();
    assert_eq!(decode(&first.bytes).unwrap().1, a);
    assert_eq!(decode(&second.unwrap().bytes).unwrap().1, b);
    assert_eq!(mesh.forwarded, 2);
    assert_eq!(mesh.bytes, 0);
    assert!(mesh.queue.is_empty());
}
#[test]
fn bounded_pair_never_searches_past_protected_ready_or_sdt() {
    let command = control(false, 10);
    for (blocker, priority) in [
        (encode(READY, &[0; 8]), 255),
        (encode(DOWN_DATA, b"\x61opaque"), 255),
        (encode(DOWN_DATA, b"\x61opaque"), 254),
    ] {
        let mut mesh = Mesh::new(Role::Rrls, 2);
        enqueue(&mut mesh, &command, 0);
        mesh.enqueue(
            Outgoing {
                command: true,
                bytes: blocker.clone(),
            },
            priority,
            0,
        );
        enqueue(&mut mesh, &control(true, 12), 0);
        let tx = mesh.begin_bounded_transmission(0, 0, true, 2).unwrap();
        assert!(tx.follower_frame().is_none());
        assert_eq!(decode(&tx.frame().bytes).unwrap().1, command);
        mesh.finish_bounded_transmission(tx, true);
        assert!(mesh.queue.iter().any(|item| item.frame.bytes == blocker));
    }
}
#[test]
fn bounded_pair_rejects_ordered_corrupt_and_oversized_followers_without_reordering() {
    let command = control(false, 10);
    let packet = serialize::unpack_packet(&command).unwrap();
    let ordered = serialize::pack_packet_with_reliable(
        &packet,
        serialize::ReliableHeader {
            flags: 0,
            seq: 7,
            ack: 0,
        },
    )
    .to_vec();
    let mut corrupt = command.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let oversized = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &std::array::from_fn::<_, 32, _>(|i| {
                sedsnet::config::DataEndpoint(u32::MAX - i as u32)
            }),
            "RF",
            11,
            Arc::from([1u8]),
        )
        .unwrap(),
    )
    .to_vec();
    for follower in [ordered, corrupt, oversized] {
        let mut mesh = Mesh::new(Role::Rrls, 2);
        enqueue(&mut mesh, &command, 0);
        enqueue(&mut mesh, &follower, 0);
        let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
        assert!(tx.follower_frame().is_none());
        assert_eq!(
            decode(&mesh.queue.front().unwrap().frame.bytes).unwrap().1,
            follower
        );
        mesh.finish_bounded_transmission(tx, true);
    }
}
#[test]
fn bounded_pair_clear_accounts_both_reserved_slots_at_full_queue() {
    let mut mesh = Mesh::new(Role::Rrls, 2);
    enqueue(&mut mesh, &control(false, 1), 0);
    enqueue(&mut mesh, &control(true, 2), 0);
    for _ in 2..MAX_FRAMES {
        mesh.enqueue(
            Outgoing {
                command: false,
                bytes: encode(DOWN_DATA, b"ordinary"),
            },
            0,
            0,
        );
    }
    let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
    assert!(tx.follower_frame().is_some());
    assert_eq!(
        mesh.queue.len() + usize::from(mesh.active_frame_count),
        MAX_FRAMES
    );
    enqueue(&mut mesh, &control(true, 3), 0);
    assert_eq!(
        mesh.queue.len() + usize::from(mesh.active_frame_count),
        MAX_FRAMES
    );
    let retained = tx.frame().bytes.len() + tx.follower_frame().unwrap().bytes.len();
    mesh.clear();
    assert_eq!(mesh.bytes, retained);
    assert!(mesh.queue.is_empty());
    mesh.finish_bounded_transmission(tx, false);
    assert_eq!(mesh.bytes, 0);
    assert_eq!(mesh.active_frame_count, 0);
    assert_eq!(mesh.forwarded, 0);
    assert_eq!(mesh.dropped, MAX_FRAMES as u64 + 1);
}
#[test]
fn bounded_pair_honors_remaining_frame_budget_and_never_waits_for_future_data() {
    let mut mesh = Mesh::new(Role::Rrls, 2);
    enqueue(&mut mesh, &control(false, 1), 0);
    enqueue(&mut mesh, &control(true, 2), 0);
    assert!(mesh.begin_bounded_transmission(0, 0, false, 0).is_none());
    let tx = mesh.begin_bounded_transmission(0, 0, false, 1).unwrap();
    assert!(tx.follower_frame().is_none());
    mesh.finish_bounded_transmission(tx, true);
    let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
    assert!(tx.follower_frame().is_none());
    mesh.finish_bounded_transmission(tx, true);
    assert!(mesh.begin_bounded_transmission(0, 0, false, 2).is_none());
}
