//! Independent metadata fairness, receipt service, campaigns and loss recovery.

use super::*;

pub(super) fn independent_address(now: u64) -> Vec<u8> {
    let ad = sedsnet::discovery::AddressAdvertisement {
        hostname: "DISCOVERY_BURST_ROUTER".into(),
        address: 101,
        requested_address: 101,
        mode: 2,
        state: 1,
        birth_ms: 0,
        owner_hash: 123,
        reachable_endpoints: vec![
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            crate::telemetry_schema::endpoint("SD_CARD"),
        ],
        reachable_network_variables: vec![
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        ],
        reachable_timesync_sources: vec!["RF".into()],
        link_capabilities: sedsnet::discovery::LinkCapabilities {
            version: 1,
            flags: 3,
            profile: 0,
            max_frame_bytes: 192,
            compact_header_target_bytes: 12,
            max_side_transport_templates: 256,
        },
    };
    let packet = sedsnet::discovery::build_discovery_address("RF", now, &ad).unwrap();
    let wire = sedsnet::wire_format::pack_packet(&packet);
    wire.to_vec()
}
#[test]
fn independent_metadata_fairness_protects_controls_and_commits_only_successful_bytes() {
    crate::telemetry_schema::initialize().unwrap();
    let wire = |name: &str, size| {
        sedsnet::wire_format::pack_packet(
            &sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                vec![0; size].into(),
            )
            .unwrap(),
        )
    };
    let mut mesh = Mesh::new(Role::Rrls, 2);
    mesh.incoming(true, &health(1, 0, false), 0);
    mesh.incoming(false, &independent_address(1), 0);
    mesh.incoming(true, &encode(UP_DATA, &independent_address(2)), 0);
    let battery = wire("BATTERY_VOLTAGE", 4);
    mesh.incoming(false, &battery, 0);
    mesh.incoming(false, &wire("FLIGHT_COMMAND", 1), 0);
    mesh.incoming(false, &wire("GPS_DATA", 12), 0);
    for expected in ["GPS_DATA", "FLIGHT_COMMAND"] {
        let frame = mesh.pop(0).unwrap();
        let (_, body) = decode(&frame.bytes).unwrap();
        assert_eq!(
            sedsnet::wire_format::peek_frame_info(body)
                .unwrap()
                .envelope
                .ty,
            crate::telemetry_schema::data_type(expected)
        );
    }
    let transmission = mesh.begin_transmission(0).unwrap();
    assert!(transmission.queued.independent_discovery());
    let cost = transmission.frame().bytes.len() as i32 + 4 + i32::from(mesh.fair_overhead_bytes);
    mesh.finish_transmission(transmission, false);
    assert_eq!(
        mesh.discovery_balance_bytes, 0,
        "failed IO earns no fairness debit"
    );
    let transmission = mesh.begin_transmission(0).unwrap();
    mesh.finish_transmission(transmission, true);
    assert_eq!(mesh.discovery_balance_bytes, 4 * cost);
    let frame = mesh.pop(0).unwrap();
    assert_eq!(decode(&frame.bytes).unwrap().1, battery.as_ref());
    let transmission = mesh.begin_transmission(0).unwrap();
    assert_eq!(
        mesh.discovery_balance_bytes, 0,
        "no credit survives a missing ordinary lane"
    );
    mesh.finish_transmission(transmission, false);
    assert_eq!(
        std::mem::size_of::<Queued>(),
        std::mem::size_of::<(Outgoing, u64, u8)>(),
        "queue metadata fits existing item padding"
    );
}
#[test]
fn receipt_service_is_latched_until_metadata_succeeds_without_idle_credit() {
    crate::telemetry_schema::initialize().unwrap();
    let mut mesh = Mesh::new(Role::Rrls, 2);
    mesh.incoming(true, &health(1, 0, false), 0);
    while mesh.pop(0).is_some() {}
    mesh.incoming(false, &independent_address(0), 0);
    mesh.note_receipt_packet_boundary(154);
    assert_eq!(mesh.discovery_balance_bytes, 0, "no idle ordinary credit");
    let battery = sedsnet::wire_format::pack_packet(
        &sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "PB",
            1,
            vec![0; 4].into(),
        )
        .unwrap(),
    );
    mesh.incoming(false, &battery, 0);
    mesh.note_receipt_packet_boundary(154);
    assert_eq!(mesh.discovery_balance_bytes, 154);
    assert!(mesh.receipt_service_pending);
    let tx = mesh.begin_transmission(0).unwrap();
    assert!(!tx.queued.independent_discovery());
    mesh.finish_transmission(tx, false);
    mesh.note_receipt_packet_boundary(154);
    assert_eq!(
        mesh.discovery_balance_bytes, 154,
        "failed IO cannot rearm compensation"
    );
    mesh.pop(0).unwrap();
    let tx = mesh.begin_transmission(0).unwrap();
    assert!(tx.queued.independent_discovery());
    assert!(
        mesh.receipt_service_pending,
        "an empty ordinary lane cannot rearm before metadata"
    );
    mesh.finish_transmission(tx, false);
    mesh.incoming(false, &battery, 0);
    mesh.note_receipt_packet_boundary(154);
    assert_eq!(
        mesh.discovery_balance_bytes, 0,
        "lane flapping cannot renew the allowance"
    );
    let tx = mesh.begin_transmission(0).unwrap();
    assert!(tx.queued.independent_discovery());
    mesh.finish_transmission(tx, true);
    assert!(!mesh.receipt_service_pending);
}
#[test]
fn repeated_new_receipts_preserve_bounded_metadata_service_under_refusal() {
    crate::telemetry_schema::initialize().unwrap();
    let wall = Instant::now();
    let mut cap = crate::comms::rfd_capacity::Capacity::new(64_000, 35, 16);
    let mut wire = receipt_test_wire::WireDrain::default();
    let mut mesh = Mesh::new(Role::Rrls, 2);
    mesh.incoming(true, &health(1, 0, false), 0);
    let mut metadata = 0;
    let mut ordinary = 0;
    let mut refused_once = false;
    for now in 0..6000 {
        if now % 500 == 0 {
            mesh.incoming(true, &health(1, (now / 500) as u32, false), now);
        }
        if now < 4000 && now % 1000 == 0 {
            mesh.incoming(false, &independent_address(now), now);
        }
        if now < 4000 && now % 100 == 0 {
            let packet = sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "PB",
                now,
                vec![0; 4].into(),
            )
            .unwrap();
            mesh.incoming(false, &sedsnet::wire_format::pack_packet(&packet), now);
        }
        if now < 4000 && now % 155 == 0 {
            let packet = sedsnet::packet::Packet::new(
                sedsnet::config::DataType::ReliableAck,
                &[sedsnet::config::DataEndpoint::TelemetryError],
                "RF",
                now,
                now.to_le_bytes().to_vec().into(),
            )
            .unwrap();
            mesh.incoming(false, &sedsnet::wire_format::pack_packet(&packet), now);
        }
        if !wire.ready(now) {
            continue;
        }
        let tx = if cap.ready(wall, Some(now)) {
            mesh.begin_transmission(now)
        } else {
            mesh.begin_critical_transmission(now, 0)
        };
        let Some(tx) = tx else {
            continue;
        };
        if !cap.ready_for(wall, Some(now), tx.closes_packet_batch()) {
            mesh.finish_transmission(tx, false);
            continue;
        }
        if tx.queued.independent_discovery() && !refused_once {
            mesh.finish_transmission(tx, false);
            refused_once = true;
            continue;
        }
        let age = now.saturating_sub(tx.queued.at);
        if tx.queued.independent_discovery() {
            metadata += 1;
            assert!(age <= 3000, "metadata service was starved: {age}");
        } else if tx.queued.priority < 254 {
            ordinary += 1;
            assert!(age <= 1500, "ordinary service was starved: {age}");
        }
        let bytes = tx.frame().bytes.len() + 4;
        wire.committed(now, bytes, 115_200);
        cap.committed(wall, Some(now), bytes);
        cap.drained_virtual(wire.stop_us());
        if tx.closes_packet_batch() {
            let contract = tx.boundary_contract();
            if cap.close_packet_batch_for_contract(wall, Some(now), contract)
                && contract.is_some_and(|(_, receipt)| receipt)
            {
                mesh.note_receipt_packet_boundary(cap.packet_idle_service_bytes());
            }
        }
        mesh.finish_transmission(tx, true);
        assert!(mesh.queue.len() <= MAX_FRAMES && mesh.bytes <= MAX_BYTES);
    }
    assert!(refused_once);
    assert_eq!(metadata, 4);
    assert_eq!(ordinary, 40);
    assert_eq!(mesh.dropped, 0);
}
#[test]
fn fair_metadata_cannot_overtake_real_sdt_chunk_bootstrap_and_compact_followers() {
    use sedsnet::router::{EndpointHandler, Router, RouterConfig};
    crate::telemetry_schema::initialize().unwrap();
    let endpoint = crate::telemetry_schema::endpoint("GROUND_STATION");
    let sensor = crate::telemetry_schema::data_type("IMU_DATA");
    let captured = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let output = captured.clone();
    let source = Router::new_with_clock(RouterConfig::new([]).with_sender("FC"), Box::new(|| 0));
    // A point-to-point radio side uses header templates (SEDSnet 7).
    // 45-byte frames carry the 45-byte canonical frame whole (41 bytes before
    // SEDSnet 10 added the 4-byte origin), so its FULL
    // template install (3 bytes longer) is chunked and the compact
    // follower is not.
    source.add_side_packed_with_options(
        "radio",
        move |bytes: &[u8]| {
            if sedsnet::side_peek::is_side_transport_frame(bytes) {
                output.lock().unwrap().push(bytes.to_vec());
            }
            Ok(())
        },
        sedsnet::router::RouterSideOptions::default()
            .with_small_packet_transport(45)
            .with_point_to_point(),
    );
    for timestamp in [1, 2] {
        source
            .tx(sedsnet::packet::Packet::new(
                sensor,
                &[endpoint],
                "FC",
                timestamp,
                vec![0; 24].into(),
            )
            .unwrap()
            .with_nonce(timestamp as u16))
            .unwrap();
    }
    let frames = captured.lock().unwrap().clone();
    assert!(
        frames.iter().any(|frame| frame[0] == 0x61),
        "actual SDK chunks the bootstrap"
    );
    assert!(
        frames
            .iter()
            .any(|frame| sedsnet::side_peek::is_side_compact_frame(frame)),
        "actual SDK compact follower"
    );
    let timestamps = Arc::new(Mutex::new(Vec::new()));
    let seen = timestamps.clone();
    let receiver = Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            endpoint,
            move |packet| {
                if packet.data_type() == sensor {
                    seen.lock().unwrap().push(packet.timestamp());
                }
                Ok(())
            },
        )]),
        Box::new(|| 0),
    );
    let side = receiver.add_side_packed_small_packets("radio", |_| Ok(()), 52);
    let mut mesh = Mesh::new(Role::Rrls, 2);
    mesh.incoming(true, &health(1, 0, false), 0);
    mesh.incoming(false, &independent_address(0), 0);
    for frame in &frames {
        mesh.incoming(false, frame, 0);
    }
    let mut forwarded = Vec::new();
    loop {
        mesh.note_receipt_packet_boundary(154);
        let Some(frame) = mesh.pop(0) else { break };
        let (_, body) = decode(&frame.bytes).unwrap();
        if sedsnet::side_peek::is_side_transport_frame(body) {
            forwarded.push(body.to_vec());
            receiver.rx_packed_from_side(body, side).unwrap();
        }
    }
    assert_eq!(
        forwarded, frames,
        "never reorder an opaque dependency stream"
    );
    assert_eq!(*timestamps.lock().unwrap(), vec![1, 2]);
}
pub(super) fn source_paced_campaign(with_discovery: bool) {
    crate::telemetry_schema::initialize().unwrap();
    fn wire(name: &str, sender: &'static str, timestamp: u64, bytes: usize) -> Vec<u8> {
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            sender,
            timestamp,
            vec![0; bytes].into(),
        )
        .unwrap();
        sedsnet::wire_format::pack_packet(&packet).to_vec()
    }
    let mut relay = Mesh::new(Role::Rrls, 2);
    let mut batteries = Vec::new();
    let mut commands = Vec::new();
    let mut gps = Vec::new();
    let mut ordinary_lateness = Vec::new();
    let mut peak = 0;
    let mut next_egress_ms = 0;
    let mut discovery_delivered = 0;
    for now in (0..=22_000u64).step_by(10) {
        if now % 500 == 0 {
            relay.incoming(true, &health(1, (now / 500) as u32, false), now);
        }
        relay.tick(now);
        if now < 20_000 && now % 5_000 == 0 {
            // The observed24-frame relay burst fits the existing64-frame cap.
            for index in 0..24 {
                let (name, bytes) = if index % 2 == 0 {
                    ("IMU_DATA", 24)
                } else {
                    ("BAROMETER_DATA", 12)
                };
                relay.incoming(false, &wire(name, "FC", now + index, bytes), now);
            }
            relay.incoming(false, &wire("BATTERY_VOLTAGE", "PB", now, 4), now);
        }
        if now < 20_000 && now % 200 == 100 {
            relay.incoming(false, &wire("IMU_DATA", "FC", now, 24), now);
            relay.incoming(false, &wire("BAROMETER_DATA", "FC", now, 12), now);
        }
        if now < 20_000 && now % 5_000 == 50 {
            let command = wire("FLIGHT_COMMAND", "FC", now, 1);
            assert!(
                sedsnet::wire_format::peek_frame_info(&command)
                    .unwrap()
                    .reliable
                    .is_some()
            );
            relay.incoming(false, &command, now);
            relay.incoming(false, &wire("GPS_DATA", "RF", now, 12), now);
        }
        if with_discovery && (5_000..7_040).contains(&now) && (now - 5_000) % 120 == 0 {
            let wire = independent_address(now);
            if ((now - 5_000) / 120) % 2 == 0 {
                relay.incoming(false, &wire, now);
            } else {
                relay.incoming(true, &encode(UP_DATA, &wire), now);
            }
        }
        peak = peak.max(relay.queue.len());
        assert!(relay.queue.len() <= MAX_FRAMES && relay.bytes <= MAX_BYTES);
        // Same16kbps share and16-byte overhead as production capacity.
        if now >= next_egress_ms
            && let Some(frame) = relay.pop(now)
        {
            let framed_cost = frame.bytes.len() as u64 + 4 + 16;
            next_egress_ms = now + (framed_cost * 8 * 1000).div_ceil(16_000);
            assert!(frame.bytes.len() + 4 <= 220);
            let (kind, body) = decode(&frame.bytes).unwrap();
            if kind != DOWN_DATA && kind != AV_BAY_DATA {
                continue;
            }
            let packet = sedsnet::wire_format::unpack_packet(body).unwrap();
            if ["BATTERY_VOLTAGE", "IMU_DATA", "BAROMETER_DATA"]
                .iter()
                .any(|name| packet.data_type() == crate::telemetry_schema::data_type(name))
            {
                ordinary_lateness.push(now - packet.timestamp());
            }
            if packet.data_type() == sedsnet::config::DataType::DiscoveryAddress {
                discovery_delivered += 1;
            } else if packet.data_type() == crate::telemetry_schema::data_type("BATTERY_VOLTAGE") {
                batteries.push((packet.timestamp(), now));
            } else if packet.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
                commands.push(now - packet.timestamp());
            } else if packet.data_type() == crate::telemetry_schema::data_type("GPS_DATA") {
                gps.push(now - packet.timestamp());
            }
        }
    }
    eprintln!(
        "RRLS_SOURCE_PACED peak={peak} battery_deliveries={batteries:?} command_delays_ms={commands:?} gps_delays_ms={gps:?} max_sensor_lateness_ms={} dropped={}",
        ordinary_lateness.iter().max().copied().unwrap_or(0),
        relay.dropped
    );
    assert!(
        ordinary_lateness.iter().all(|delay| *delay <= 1500),
        "sensor lateness remains bounded"
    );
    assert_eq!(
        discovery_delivered,
        if with_discovery { 17 } else { 0 },
        "all independent route snapshots must survive fair service"
    );
    assert!(peak >= 24, "exercise the measured burst depth");
    assert_eq!(
        batteries.len(),
        4,
        "every sparse5s report must survive the bounded burst"
    );
    assert!(
        batteries
            .windows(2)
            .all(|pair| pair[1].1 - pair[0].1 <= 5_500)
    );
    assert_eq!(commands.len(), 4);
    assert!(commands.iter().all(|delay| *delay <= 500));
    assert_eq!(gps.len(), 4);
    assert!(gps.iter().all(|delay| *delay <= 500));
    assert_eq!(relay.dropped, 0, "do not hide expired accepted telemetry");
}
#[test]
fn source_paced_sparse_telemetry_survives_bursts_without_delaying_controls() {
    source_paced_campaign(false);
}
#[test]
fn discovery_burst_byte_fairness_preserves_sparse_reports_and_controls() {
    source_paced_campaign(true);
}
#[test]
fn gps_uses_real_schema_priority_and_latest_value() {
    crate::telemetry_schema::initialize().unwrap();
    let mut r = Mesh::new(Role::Rrls, 2);
    r.incoming(true, &health(1, 0, false), 0);
    r.incoming(false, b"bulk fragment", 1);
    for timestamp in [10, 20] {
        let pkt = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("GPS_DATA"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            timestamp,
            vec![0; 12].into(),
        )
        .unwrap();
        r.incoming(false, &sedsnet::wire_format::pack_packet(&pkt), 1);
    }
    assert_eq!(r.queue.len(), 2);
    let f = r.pop(1).unwrap();
    let (_, bytes) = decode(&f.bytes).unwrap();
    assert_eq!(
        sedsnet::wire_format::unpack_packet(bytes)
            .unwrap()
            .timestamp(),
        20
    );
}
#[test]
fn ten_minutes_of_mesh_loss_recovery_and_commands_remain_bounded() {
    let mut p = Mesh::new(Role::Primary, 1);
    let mut r = Mesh::new(Role::Rrls, 2);
    let mut downlinks = 0;
    let mut uplinks = 0;
    let mut relayed = 0;
    for now in (0..600_000).step_by(50) {
        let direct = now < 60_000 || (120_000..240_000).contains(&now) || now >= 300_000;
        if direct {
            p.direct(now);
        }
        p.tick(now);
        while let Some(frame) = p.pop(now) {
            r.incoming(frame.command, &frame.bytes, now);
        }
        r.tick(now);
        if now % 200 == 0 {
            if direct {
                downlinks += 1;
            }
            r.incoming(false, b"unchanged opaque telemetry fragment", now);
            // The RRLS keeps hearing the AV bay while the primary does not.
            r.av_bay_heard = Some(now);
        }
        if !direct && now % 1000 == 0 && p.active(now) {
            let f = p.local_tx(false, b"original command bytes", now).unwrap();
            r.incoming(f.command, &f.bytes, now);
        }
        while let Some(frame) = r.pop(now) {
            if decode(&frame.bytes).is_some_and(|(kind, _)| kind == AV_BAY_DATA) {
                assert_eq!(decode(&frame.bytes).unwrap().1, b"original command bytes");
                uplinks += 1;
            } else if frame.command {
                if let Some(data) = p.incoming(true, &frame.bytes, now) {
                    assert_eq!(data.bytes, b"unchanged opaque telemetry fragment");
                    downlinks += 1;
                    relayed += 1;
                }
            } else {
                assert_eq!(frame.bytes, b"original command bytes");
                uplinks += 1;
            }
        }
        assert!(r.queue.len() <= MAX_FRAMES && r.bytes <= MAX_BYTES);
    }
    assert!(relayed > 550 && uplinks > 100 && downlinks > 2900);
    assert!(!p.active(599_950) && !r.active(599_950));
}
#[test]
fn relay_activity_counters_exclude_presence_and_cancelled_work() {
    let mut relay = Mesh::new(Role::Rrls, 2);
    relay.enqueue(
        Outgoing {
            command: true,
            bytes: encode(READY, &[0; 8]),
        },
        255,
        0,
    );
    assert!(relay.pop(0).is_some());
    assert_eq!(relay.forwarded, 1);
    assert_eq!(relay.relayed_frames, 0);
    relay.incoming(true, &health(1, 0, false), 1);
    relay.incoming(false, b"application", 2);
    let frame = relay.pop(2).unwrap();
    assert_eq!(relay.relayed_frames, 1);
    assert_eq!(relay.relay_envelope_bytes, frame.bytes.len() as u64);
    relay.incoming(false, b"queued before restore", 3);
    relay.incoming(true, &health(1, 1, true), 4);
    assert!(relay.pop(4).is_none());
    assert_eq!(
        relay.relayed_frames, 1,
        "cancelled work is not transmitted relay traffic"
    );
    relay.incoming(false, b"standby traffic", 5);
    assert!(relay.pop(5).is_none());
    assert_eq!(relay.relayed_frames, 1);
}
#[test]
fn standby_is_receive_only_and_never_repeats_packets() {
    let mut m = Mesh::new(Role::Rrls, 2);
    m.incoming(true, &health(1, 0, true), 0);
    assert_eq!(m.incoming(false, b"data", 1).unwrap().bytes, b"data");
    assert!(m.pop(1).is_none());
    assert!(m.local_tx(false, b"command", 1).is_none());
}
#[test]
fn loss_activates_only_a_live_primary_lease() {
    let mut m = Mesh::new(Role::Rrls, 2);
    assert!(!m.active(10_000));
    m.incoming(true, &health(1, 0, false), 10_000);
    assert!(m.active(10_001));
    assert!(!m.active(10_000 + RRLS_RELAY_LEASE_MS));
}
#[test]
fn corrupt_and_replayed_health_cannot_extend_the_lease() {
    let mut m = Mesh::new(Role::Rrls, 2);
    let h = health(1, 3, false);
    m.incoming(true, &h, 0);
    m.incoming(true, &h, RRLS_RELAY_LEASE_MS - 1);
    assert!(!m.active(RRLS_RELAY_LEASE_MS + 1));
    let mut bad = health(1, 4, false);
    bad[8] ^= 1;
    m.incoming(true, &bad, RRLS_RELAY_LEASE_MS + 1_000);
    assert!(!m.active(RRLS_RELAY_LEASE_MS + 1_001));
}
#[test]
fn active_relay_preserves_fragments_and_does_not_echo_wrappers() {
    let mut r = Mesh::new(Role::Rrls, 2);
    r.incoming(true, &health(1, 0, false), 0);
    r.incoming(false, b"opaque transport fragment", 1);
    let f = r.pop(1).unwrap();
    let mut p = Mesh::new(Role::Primary, 1);
    assert_eq!(
        p.incoming(true, &f.bytes, 1).unwrap().bytes,
        b"opaque transport fragment"
    );
    assert!(r.incoming(true, &f.bytes, 2).is_none());
    assert!(r.pop(2).is_none());
}
#[test]
fn uplink_is_not_replayed_after_recovery() {
    let mut r = Mesh::new(Role::Rrls, 2);
    r.incoming(true, &health(1, 0, false), 0);
    r.incoming(true, &encode(UP_DATA, b"cmd"), 1);
    r.incoming(true, &health(1, 1, true), 2);
    assert!(r.pop(2).is_none());
    r.incoming(true, &encode(UP_DATA, b"cmd"), 3);
    assert!(r.pop(3).is_none());
}
#[test]
fn relayed_frames_do_not_restore_the_direct_link() {
    let mut p = Mesh::new(Role::Primary, 1);
    p.assume_listening_since_boot_for_test();
    p.tick(3001);
    let mut proof = 1u32.to_le_bytes().to_vec();
    proof.extend_from_slice(&0u32.to_le_bytes());
    p.incoming(true, &encode(READY, &proof), 3001);
    assert!(p.active(3001));
    p.incoming(true, &encode(DOWN_DATA, b"data"), 4000);
    p.tick(4000);
    assert!(p.active(4000));
}
#[test]
fn fallback_air_shares_match_advertised_request_and_recovery() {
    let mut primary = Mesh::new(Role::Primary, 1);
    let mut relay = Mesh::new(Role::Rrls, 2);
    assert_eq!(primary.recovery_air_share(0), None);
    assert_eq!(relay.recovery_air_share(0), None);
    primary.tick(3_000);
    assert!(!primary.active(3_000), "no READY proof yet");
    assert!(primary.fallback, "relay requested");
    assert_eq!(
        primary.recovery_air_share(3_000),
        None,
        "the primary keeps its share"
    );
    relay.incoming(true, &health(1, 0, false), 3_000);
    assert_eq!(relay.recovery_air_share(3_000), Some(35));
    assert!(
        40 + 25 + 35 <= 100,
        "legacy RF40, the primary's full share and the relay fit the link"
    );
    let mut now = 3_100;
    while now <= 3_100 + RELAY_MIN_DWELL_MS {
        primary.direct(now);
        primary.tick(now);
        now += 500;
    }
    assert_eq!(primary.recovery_air_share(now), None);
    relay.incoming(true, &health(1, 1, true), now);
    assert_eq!(relay.recovery_air_share(now), None);
}
#[test]
fn observation_refresh_only_while_primary_reports_direct_link() {
    let mut rrls = Mesh::new(Role::Rrls, 2);
    assert!(!rrls.observation_refresh_allowed(1_000), "no primary heard");
    rrls.incoming(true, &health(1, 1, true), 1_000);
    assert!(rrls.observation_refresh_allowed(1_500));
    assert!(
        !rrls.observation_refresh_allowed(1_000 + LEASE_MS),
        "stale HEALTH"
    );
    rrls.incoming(true, &health(1, 2, false), 2_000);
    assert!(
        !rrls.observation_refresh_allowed(2_100),
        "relaying needs the air"
    );
    let primary = Mesh::new(Role::Primary, 1);
    assert!(!primary.observation_refresh_allowed(0));
}
#[test]
fn verified_peer_exchange_shows_standby_rrls_without_radio_traffic() {
    let mut primary = Mesh::new(Role::Primary, 1);
    assert_eq!(primary.topology_observation(1_000).peer_age_ms, None);
    let queued = primary.queue.len();
    primary.note_verified_peer(1_000);
    primary.note_verified_peer(900);
    assert_eq!(primary.queue.len(), queued, "presence sends nothing");
    let seen = primary.topology_observation(5_000);
    assert_eq!(
        seen.peer_age_ms,
        Some(4_000),
        "a delayed note never moves presence back"
    );
    assert!(
        !seen.relaying && !seen.command_ready,
        "presence grants no lease"
    );
    let mut rrls = Mesh::new(Role::Rrls, 2);
    rrls.note_verified_peer(1_000);
    assert_eq!(rrls.topology_peer_seen, None);
}
#[test]
fn one_hz_direct_reports_restore_without_a_false_relay_request() {
    let mut primary = Mesh::new(Role::Primary, 1);
    primary.tick(3_000);
    assert!(primary.fallback);
    // One-Hz reports count as continuous; restoration still waits for
    // both RESTORE_MS of them and the relay's minimum dwell.
    let mut now = 3_100;
    while now < 3_000 + RELAY_MIN_DWELL_MS {
        primary.direct(now);
        primary.tick(now);
        assert!(primary.fallback, "relay keeps its minimum dwell");
        now += 1_000;
    }
    primary.direct(now);
    primary.tick(now);
    assert!(
        !primary.fallback,
        "one-Hz reports keep the direct link live and restore it"
    );
    // A real loss right after a restore waits for the direct dwell.
    let restored_at = now;
    primary.tick(now + LOSS_MS);
    assert!(!primary.fallback, "no flap back within the direct dwell");
    primary.tick(restored_at + DIRECT_MIN_DWELL_MS);
    assert!(
        primary.fallback,
        "a sustained loss still requests the relay"
    );
    assert_eq!(primary.relay_transitions, 3);
}
#[test]
fn direct_loss_gap_restarts_the_restoration_hysteresis() {
    let mut primary = Mesh::new(Role::Primary, 1);
    primary.tick(3_000);
    // Frames separated by a gap of DIRECT_GAP_MS or more restart it.
    let mut now = 3_100;
    while now < 3_000 + RELAY_MIN_DWELL_MS + RESTORE_MS {
        primary.direct(now);
        primary.tick(now);
        now += DIRECT_GAP_MS;
    }
    assert!(
        primary.fallback,
        "gapped frames never form a continuous direct path"
    );
    let since = now;
    while now < since + RESTORE_MS {
        primary.direct(now);
        primary.tick(now);
        assert!(primary.fallback);
        now += 500;
    }
    primary.direct(now);
    primary.tick(now);
    assert!(!primary.fallback, "continuous direct frames restore");
}
#[test]
fn sparse_direct_bursts_never_flap_the_relay() {
    // Live 2026-11-08: the RF board restarted its router every 2-3 s, so
    // only a discovery burst arrived every 2-3.3 s. The old rule (3 s
    // loss, 2 s restore, restoration reset only by a 3 s gap) flapped.
    let mut primary = Mesh::new(Role::Primary, 1);
    let mut changes = 0;
    let mut last = primary.fallback;
    let gaps = [2_300u64, 3_300, 2_100, 2_900, 3_350, 2_500];
    let mut now = 0;
    for i in 0..400 {
        let next = now + gaps[i % gaps.len()];
        for t in (now..next).step_by(100) {
            primary.tick(t);
            if primary.fallback != last {
                changes += 1;
                last = primary.fallback;
            }
        }
        now = next;
        primary.direct(now);
    }
    assert!(primary.fallback, "sparse bursts are not a direct path");
    assert_eq!(changes, 1, "exactly one request, never a flap");
    let d = primary.relay_decision(now);
    assert!(d.relay_requested && d.transitions == 1);
    assert!(d.reason.unwrap().starts_with("no direct AV-bay frame"));
}
#[test]
fn stable_direct_recovery_has_hysteresis() {
    let mut p = Mesh::new(Role::Primary, 1);
    p.tick(3001);
    for now in (3100..=5100).step_by(100) {
        p.direct(now);
        p.tick(now);
    }
    assert!(!p.active(5100));
}
#[test]
fn queue_is_bounded_and_gps_precedes_bulk() {
    let mut m = Mesh::new(Role::Rrls, 2);
    for _ in 0..1000 {
        m.enqueue(
            Outgoing {
                command: false,
                bytes: vec![0; 1000],
            },
            128,
            0,
        );
    }
    assert!(m.queue.len() <= MAX_FRAMES && m.bytes <= MAX_BYTES);
    m.enqueue(
        Outgoing {
            command: true,
            bytes: encode(DOWN_DATA, b"gps"),
        },
        255,
        1,
    );
    assert_eq!(decode(&m.pop(1).unwrap().bytes).unwrap().1, b"gps");
    assert!(m.dropped > 0);
}
#[test]
fn obsolete_traffic_expires() {
    let mut m = Mesh::new(Role::Rrls, 2);
    m.enqueue(
        Outgoing {
            command: false,
            bytes: vec![1],
        },
        128,
        0,
    );
    assert!(m.pop(251).is_none());
}
#[test]
fn health_session_restart_requires_expired_previous_lease() {
    let mut m = Mesh::new(Role::Rrls, 2);
    m.incoming(true, &health(1, 0, true), 0);
    m.incoming(true, &health(3, 0, false), 1);
    assert!(!m.active(1));
    m.incoming(true, &health(3, 0, false), 2001);
    assert!(m.active(2001));
}
