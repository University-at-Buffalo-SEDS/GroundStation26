//! Direct and relayed frames, serial failures and relay pacing.

use super::*;

#[test]
fn lean_v4_direct_frames_prevent_false_relay_fallback_and_real_loss_recovers() {
    const FIXTURES: &str = "GS_RRLS_LEAN_FIXTURES";
    if let Ok(encoded) = std::env::var(FIXTURES) {
        let fixtures: Vec<Vec<u8>> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(fixtures.len(), 4);
        crate::telemetry_schema::initialize().unwrap();
        let mut primary = Mesh::new(Role::Primary, 1);
        // This fresh process did not serialize the sources, so the actual
        // SDK exposes their lean numeric identities as an @addr alias.
        for (index, wire) in fixtures.iter().enumerate() {
            let info = sedsnet::wire_format::peek_frame_info(wire).unwrap();
            assert!(info.envelope.sender.starts_with("@addr:"));
            assert_ne!(info.envelope.source_address, 0);
            let at = index as u64 * 1000;
            primary.incoming(false, wire, at).unwrap();
            primary.relay_seen = Some(at);
            primary.tick(at);
            assert!(!primary.active(at));
            assert_eq!(primary.last_direct, Some(at));
        }
        let last = 3000;
        let mut broken = fixtures[0].clone();
        *broken.last_mut().unwrap() ^= 1;
        primary.incoming(false, &broken, last + 100);
        assert_eq!(
            primary.last_direct,
            Some(last),
            "invalid CRC cannot renew direct liveness"
        );
        primary.incoming(true, &encode(DOWN_DATA, &fixtures[0]), last + 200);
        assert_eq!(
            primary.last_direct,
            Some(last),
            "relay data cannot renew direct liveness"
        );
        let lost_at = last + LOSS_MS;
        primary.relay_seen = Some(lost_at);
        primary.tick(lost_at);
        assert!(
            primary.active(lost_at),
            "real direct loss must enable a live relay"
        );
        assert_eq!(
            decode(&primary.local_tx(false, b"pending", lost_at).unwrap().bytes)
                .unwrap()
                .0,
            UP_DATA
        );
        let restored = lost_at + RELAY_MIN_DWELL_MS;
        for at in (lost_at + 100..restored).step_by(500) {
            primary.incoming(false, &fixtures[0], at);
            primary.relay_seen = Some(at);
            primary.tick(at);
            assert!(primary.active(at), "relay keeps its minimum dwell");
        }
        primary.incoming(false, &fixtures[0], restored);
        primary.tick(restored);
        assert!(
            !primary.active(restored),
            "stable direct recovery must exit fallback"
        );
        assert_eq!(
            decode(&primary.local_tx(false, b"pending", restored).unwrap().bytes)
                .unwrap()
                .0,
            AV_BAY_DATA
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let fixtures: Vec<Vec<u8>> = ["RF", "FC", "PB", "NEW_SENSOR_ROUTER"]
        .iter()
        .enumerate()
        .map(|(index, sender)| {
            let ty = if index < 3 {
                crate::telemetry_schema::data_type("GPS_DATA")
            } else {
                sedsnet::config::DataType::identity("FUTURE_LINK_METADATA")
            };
            let packet = sedsnet::packet::Packet::new(
                ty,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                sender,
                1,
                vec![0; 12].into(),
            )
            .unwrap();
            sedsnet::wire_format::pack_packet(&packet).to_vec()
        })
        .collect();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "rrls::tests::relay_and_direct::lean_v4_direct_frames_prevent_false_relay_fallback_and_real_loss_recovers", "--nocapture"])
        .env(FIXTURES, serde_json::to_string(&fixtures).unwrap())
        .output().unwrap();
    assert!(
        output.status.success(),
        "fresh-process actual lean codec regression failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn direct_ground_uplink_is_namespaced_away_from_rocket_templates() {
    let p = Mesh::new(Role::Primary, 1);
    let mut r = Mesh::new(Role::Rrls, 2);
    let f = p
        .local_tx(false, b"ground-side compact template", 0)
        .unwrap();
    assert!(f.command);
    assert_eq!(decode(&f.bytes).unwrap().0, AV_BAY_DATA);
    let observed = r.incoming(f.command, &f.bytes, 0).unwrap();
    assert!(!observed.command);
    assert_eq!(observed.bytes, b"ground-side compact template");
    assert!(r.pop(0).is_none());
}
#[test]
fn ground_data_is_observed_without_local_command_delivery_or_unleased_relay() {
    let mut relay = Mesh::new(Role::Rrls, 2);
    let data = encode(UP_DATA, b"opaque ground SDK data");
    let observed = relay.incoming(true, &data, 0).unwrap();
    assert!(!observed.command);
    assert_eq!(observed.bytes, b"opaque ground SDK data");
    assert!(
        relay.queue.is_empty(),
        "unleased observation never forwards"
    );
    assert!(
        relay
            .incoming(true, &encode(UP_COMMAND, b"command"), 0)
            .is_none()
    );
    assert!(relay.queue.is_empty());
    relay.incoming(true, &health(1, 0, false), 1);
    let observed = relay.incoming(true, &data, 1).unwrap();
    assert!(
        relay.queue.is_empty(),
        "a relay that cannot hear the AV bay never repeats the uplink"
    );
    assert_eq!(relay.relay_suppressed_no_av_bay, 1);
    relay.av_bay_heard = Some(1);
    let observed_again = relay.incoming(true, &data, 1).unwrap();
    assert_eq!(observed_again.bytes, observed.bytes);
    assert!(!observed.command);
    assert_eq!(
        decode(&relay.queue.back().unwrap().frame.bytes).unwrap().0,
        AV_BAY_DATA
    );
    assert!(
        relay
            .incoming(true, &encode(UP_COMMAND, b"command"), 1)
            .is_none()
    );
    assert_eq!(
        decode(&relay.queue.back().unwrap().frame.bytes).unwrap().0,
        AV_BAY_COMMAND
    );
}
#[test]
fn shared_template_ids_are_classified_in_independent_radio_namespaces() {
    crate::telemetry_schema::initialize().unwrap();
    let canonical = |name: &str| {
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            1,
            vec![0; if name == "HEARTBEAT" { 0 } else { 12 }].into(),
        )
        .unwrap();
        sedsnet::wire_format::pack_packet_with_reliable(
            &packet,
            sedsnet::wire_format::ReliableHeader {
                flags: sedsnet::wire_format::RELIABLE_FLAG_UNSEQUENCED,
                seq: 0,
                ack: 0,
            },
        )
    };
    let wrap = crate::side_frame_test_support::side_frame;
    let mut gps = vec![7];
    gps.extend_from_slice(&canonical("GPS_DATA"));
    let mut heartbeat = vec![7];
    heartbeat.extend_from_slice(&canonical("HEARTBEAT"));
    let compact = wrap(4, &[0, 7, 12, 1, 0, 0]);
    let mut relay = Mesh::new(Role::Rrls, 2);
    assert_eq!(relay.classify(&wrap(1, &gps)).unwrap().priority, 255);
    relay.incoming(true, &encode(AV_BAY_DATA, &wrap(1, &heartbeat)), 0);
    assert_eq!(relay.classify(&compact).unwrap().priority, 255);
    assert_eq!(
        relay.classify_namespace(&compact, true).unwrap().priority,
        253
    );
    assert_eq!(
        std::mem::size_of::<TemplateClass>(),
        std::mem::size_of::<(u32, FrameClass)>(),
        "namespace tag fits existing cache entry padding"
    );
    assert_eq!(relay.templates.len(), 2);
}
#[test]
fn compact_gps_keeps_priority_without_decoding_or_coalescing_payloads() {
    crate::telemetry_schema::initialize().unwrap();
    let p = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "RF",
        1,
        vec![0; 12].into(),
    )
    .unwrap();
    let mut full = vec![7];
    full.extend_from_slice(&sedsnet::wire_format::pack_packet(&p));
    let wrap = crate::side_frame_test_support::side_frame;
    let mut r = Mesh::new(Role::Rrls, 2);
    r.incoming(true, &health(1, 0, false), 0);
    assert_eq!(r.classify(&wrap(1, &full)).unwrap().priority, 255);
    let compact = wrap(4, &[0, 7, 12, 1, 0, 0]);
    assert_eq!(r.classify(&compact).unwrap().priority, 255);
    r.incoming(false, &compact, 1);
    r.incoming(false, &compact, 2);
    assert_eq!(r.queue.len(), 2, "opaque delta frames must retain order");
    let mut bad = compact.clone();
    bad[5] ^= 1;
    assert!(r.classify(&bad).is_none());
}
#[test]
fn disconnected_rrls_keeps_direct_commands_and_expired_proofs_restore_direct() {
    let mut p = Mesh::new(Role::Primary, 1);
    p.assume_listening_since_boot_for_test();
    p.tick(3001);
    assert!(!p.active(3001));
    assert_eq!(
        decode(&p.local_tx(false, b"cmd", 3001).unwrap().bytes)
            .unwrap()
            .0,
        AV_BAY_DATA
    );
    let mut proof = 1u32.to_le_bytes().to_vec();
    proof.extend_from_slice(&0u32.to_le_bytes());
    p.incoming(true, &encode(READY, &proof), 3001);
    assert!(p.active(3001));
    assert_eq!(
        decode(&p.local_tx(false, b"cmd", 3001).unwrap().bytes)
            .unwrap()
            .0,
        UP_DATA
    );
    p.incoming(true, &encode(READY, &proof), 4999);
    assert!(
        !p.active(5001),
        "duplicate readiness cannot renew an unplugged relay"
    );
    assert_eq!(
        decode(&p.local_tx(false, b"cmd", 5001).unwrap().bytes)
            .unwrap()
            .0,
        AV_BAY_DATA
    );
}
#[test]
fn protected_mesh_service_leaves_lower_priority_bytes_owned_and_queued() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.tick(0);
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(SETTINGS, b"settings"),
        },
        20,
        0,
    );
    let health = mesh.begin_transmission_at_priority(0, 255).unwrap();
    assert_eq!(decode(&health.frame().bytes).unwrap().0, HEALTH);
    mesh.finish_transmission(health, true);
    let owned = mesh.bytes;
    assert!(mesh.begin_transmission_at_priority(1, 255).is_none());
    assert_eq!(mesh.bytes, owned);
    assert_eq!(mesh.queue.len(), 1);
    let settings = mesh.begin_transmission(1).unwrap();
    assert_eq!(decode(&settings.frame().bytes).unwrap().0, SETTINGS);
    mesh.finish_transmission(settings, true);
    assert_eq!(mesh.bytes, 0);
}
#[test]
fn serial_failure_keeps_the_frame_and_reservation_until_success() {
    let mut mesh = Mesh::new(Role::Rrls, 2);
    for byte in 0..4 {
        mesh.enqueue(
            Outgoing {
                command: false,
                bytes: vec![byte],
            },
            254,
            0,
        );
    }
    let transmission = mesh.begin_transmission(0).unwrap();
    assert_eq!(transmission.frame().bytes, [0]);
    let payload_pointer = transmission.frame().bytes.as_ptr();
    assert_eq!(mesh.bytes, 4);
    assert_eq!(mesh.forwarded, 0);
    assert!(mesh.begin_transmission(0).is_none());
    assert!(mesh.finish_transmission(transmission, false).is_none());
    assert_eq!(mesh.bytes, 4);
    for byte in 0..4 {
        let frame = mesh.pop(0).unwrap();
        assert_eq!(frame.bytes, [byte]);
        if byte == 0 {
            assert_eq!(
                frame.bytes.as_ptr(),
                payload_pointer,
                "retry copied the payload"
            );
        }
    }
    assert_eq!(mesh.forwarded, 4);
    assert_eq!(mesh.bytes, 0);
}
#[test]
fn active_serial_frame_stays_inside_queue_limits_and_survives_clear() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    for byte in 0..MAX_FRAMES {
        mesh.enqueue(
            Outgoing {
                command: false,
                bytes: vec![byte as u8],
            },
            254,
            0,
        );
    }
    let transmission = mesh.begin_transmission(0).unwrap();
    for _ in 0..MAX_FRAMES {
        mesh.enqueue(
            Outgoing {
                command: false,
                bytes: vec![99],
            },
            254,
            0,
        );
        assert_eq!(mesh.queue.len() + 1, MAX_FRAMES);
        assert_eq!(mesh.bytes, MAX_FRAMES);
    }
    mesh.clear();
    assert_eq!(
        mesh.bytes, 1,
        "clear cannot release an active write's bytes"
    );
    assert!(mesh.queue.is_empty());
    mesh.finish_transmission(transmission, true);
    assert_eq!(mesh.bytes, 0);
    assert_eq!(mesh.forwarded, 1);
}
#[test]
fn active_settings_keep_clear_semantics_and_prevent_false_queue_admission() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.authenticated_settings_peer(0);
    for byte in 0..MAX_FRAMES {
        mesh.enqueue(
            Outgoing {
                command: false,
                bytes: vec![byte as u8],
            },
            254,
            0,
        );
    }
    let transmission = mesh.begin_transmission(0).unwrap();
    let drops = mesh.dropped;
    assert!(!mesh.queue_settings(b"not accepted", 0));
    assert_eq!(
        mesh.dropped, drops,
        "settings cannot evict already admitted traffic"
    );
    mesh.finish_transmission(transmission, true);
    mesh.clear();
    assert!(mesh.queue_settings(b"accepted", 0));
    let transmission = mesh.begin_transmission(0).unwrap();
    let expected = transmission.frame().bytes.clone();
    mesh.clear();
    mesh.finish_transmission(transmission, false);
    assert_eq!(mesh.pop(0).unwrap().bytes, expected);
    assert_eq!(mesh.bytes, 0);
}
#[test]
fn topology_clear_during_failed_write_does_not_restore_old_route_frames() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enqueue(
        Outgoing {
            command: false,
            bytes: vec![1],
        },
        254,
        0,
    );
    let transmission = mesh.begin_transmission(0).unwrap();
    mesh.clear();
    mesh.finish_transmission(transmission, false);
    assert_eq!(mesh.bytes, 0);
    assert_eq!(mesh.dropped, 1);
    assert_eq!(mesh.forwarded, 0);
    assert!(mesh.pop(0).is_none());
}
#[test]
fn failed_serial_write_does_not_renew_deadline_or_block_new_priority() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.enqueue(
        Outgoing {
            command: false,
            bytes: vec![1],
        },
        2,
        0,
    );
    let transmission = mesh.begin_transmission(0).unwrap();
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: vec![2],
        },
        254,
        100,
    );
    mesh.finish_transmission(transmission, false);
    assert_eq!(mesh.pop(100).unwrap().bytes, [2]);
    assert!(
        mesh.pop(251).is_none(),
        "failed bulk retains its original age"
    );
    assert_eq!(mesh.dropped, 1);
    assert_eq!(mesh.bytes, 0);
}
#[test]
fn equal_priority_commands_remain_fifo() {
    let mut m = Mesh::new(Role::Rrls, 2);
    for b in 0..10 {
        m.enqueue(
            Outgoing {
                command: false,
                bytes: vec![b],
            },
            254,
            0,
        );
    }
    for b in 0..10 {
        assert_eq!(m.pop(1).unwrap().bytes, vec![b]);
    }
}
#[test]
fn reliable_telemetry_headers_preserve_schema_priority() {
    crate::telemetry_schema::initialize().unwrap();
    for name in ["BATTERY_VOLTAGE", "BATTERY_CURRENT", "FLIGHT_COMMAND"] {
        let ty = crate::telemetry_schema::data_type(name);
        assert!(sedsnet::is_reliable_type(ty));
        let payload = if name == "FLIGHT_COMMAND" {
            vec![1]
        } else {
            vec![0; 4]
        };
        let packet = sedsnet::packet::Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            0,
            payload.into(),
        )
        .unwrap();
        for flags in [0, sedsnet::wire_format::RELIABLE_FLAG_UNSEQUENCED] {
            let wire = sedsnet::wire_format::pack_packet_with_reliable(
                &packet,
                sedsnet::wire_format::ReliableHeader {
                    flags,
                    seq: 7,
                    ack: 0,
                },
            );
            let mut relay = Mesh::new(Role::Rrls, 2);
            let expected = if name == "FLIGHT_COMMAND" {
                254
            } else {
                sedsnet::transport_priority(ty)
            };
            assert_eq!(
                relay.classify(&wire).unwrap().priority,
                expected,
                "{name} flags{flags}"
            );
        }
    }
}
/// Relay share against the downlink the RRLS hears and must forward. Run
/// with RELAY_HEARD_AIR=1 to print the rates; returns (offered, sent) B/s.
pub(super) fn relay_pacing_rates(charge_heard: bool, share: u8) -> (f64, f64) {
    use crate::comms::rfd_capacity::{Capacity, Defaults, HeardAir};
    use crate::comms::virtual_uart::WireDrain;
    let mut cap = Capacity::from_defaults(
        115_200,
        Defaults {
            air_bps: 30_000,
            overhead_bytes: 16,
            packet_burst_ms: 250,
            packet_gap_ms: 15,
            host_share_percent: 100,
        },
    );
    let wall = std::time::Instant::now();
    cap.apply_recovery_share(Some(share), wall, Some(1_000));
    let mut heard = HeardAir::default();
    let mut wire = WireDrain::default();
    // The sim's RF downlink during a relay (run pyroB, 236-268 s): about
    // 33 frames/s, 839 B/s at the RF UART. The RRLS hears all of it (plus
    // modem packet overhead) and forwards each frame in a 1 B self-checked RR envelope.
    let (frame, period_ms) = (25u64, 30u64);
    let mut queue = 0u64;
    let (mut offered, mut sent) = (0u64, 0u64);
    for now in 1_000u64..21_000 {
        if now % period_ms == 0 {
            if charge_heard {
                heard.charge(&mut cap, wall, Some(now), frame + 16);
            }
            queue += 1;
            offered += frame + RR_SELF_CHECKED_OVERHEAD as u64 + 8;
        }
        if queue > 0 && wire.ready(now) && cap.ready_for(wall, Some(now), false) {
            let len = (frame + RR_SELF_CHECKED_OVERHEAD as u64 + 8) as usize;
            cap.committed(wall, Some(now), len);
            wire.committed(now, len, 115_200);
            cap.drained_virtual(wire.stop_us());
            queue -= 1;
            sent += len as u64;
        }
    }
    (offered as f64 / 20.0, sent as f64 / 20.0)
}
/// The heard-air decision comms/air_turn.rs applies, driven by the real Mesh.
#[test]
fn relaying_rrls_does_not_pay_for_the_downlink_it_relays() {
    crate::telemetry_schema::initialize().unwrap();
    let mut relay = Mesh::new(Role::Rrls, 2);
    assert!(
        relay.charges_heard_air(0),
        "an RRLS in standby charges heard air"
    );
    relay.incoming(true, &health(1, 0, false), 0);
    assert!(
        relay.active(0) && !relay.charges_heard_air(0),
        "a relaying RRLS does not"
    );
    let primary = Mesh::new(Role::Primary, 1);
    assert!(
        primary.charges_heard_air(0),
        "the primary keeps charging the RF air it hears"
    );
    // What that decision is worth at the drain profile, 35% relay share:
    let (offered, relaying) = relay_pacing_rates(relay.charges_heard_air(0), 35);
    let (_, charged) = relay_pacing_rates(primary.charges_heard_air(0), 35);
    eprintln!(
        "RELAY_PACING offered={offered:.0} relaying_rrls={relaying:.0} charged={charged:.0} B/s"
    );
    assert!(
        relaying >= 2.0 * charged,
        "the relay is not starved by its own heard charge: {relaying:.0} vs {charged:.0} B/s"
    );
    assert!(
        charged < 0.5 * offered,
        "the same heard downlink still charges a charged host: {charged:.0} of {offered:.0} B/s"
    );
}
/// Even uncharged, the 35% share carries about 68% of the measured
/// downlink: 9 B of envelope and UART framing per 25 B frame. Needs the RRLS to batch
/// queued downlink frames per UART write, as the station does.
#[test]
#[ignore = "per-frame overhead: needs RRLS downlink batching"]
fn rrls_relay_share_carries_the_downlink_it_hears() {
    let (offered, sent) = relay_pacing_rates(false, 35);
    assert!(
        sent >= 0.95 * offered,
        "the 35% relay share carries the downlink: {sent:.0} of {offered:.0} B/s"
    );
}
/// pyroI (candidate 7ad9582): the RRLS heard the operator's ABORT and
/// queued it at priority 0, ABORT's schema priority, behind the relayed
/// downlink, where it expired unsent. FC latched the Abort only 6.9 s
/// after the operator pressed it, from the GS's later re-send.
#[test]
fn a_relayed_abort_goes_ahead_of_relayed_telemetry() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = |name: &str, payload: Vec<u8>| {
        sedsnet::wire_format::pack_packet(
            &sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                "GS",
                1,
                payload.into(),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.incoming(true, &health(1, 0, false), 0);
    rr.av_bay_heard = Some(10);
    // Relayed downlink already waiting, then the operator's Abort.
    rr.incoming(
        true,
        &encode(DOWN_DATA, &packet("BATTERY_VOLTAGE", vec![0; 4])),
        10,
    );
    rr.incoming(
        true,
        &encode(UP_DATA, &packet("ABORT", b"SEDS_MANUAL_ABORT_V1:".to_vec())),
        10,
    );
    let abort = rr
        .queue
        .iter()
        .find(|q| kind_of(&q.frame.bytes) == Some(AV_BAY_DATA))
        .expect("the Abort is queued for the AV bay");
    assert!(
        abort.priority >= 254,
        "relayed Abort priority {}",
        abort.priority
    );
    let first = rr.pop(10).expect("a frame goes");
    assert_eq!(
        decode(&first.bytes).unwrap().0,
        AV_BAY_DATA,
        "the Abort goes first"
    );
}
#[test]
fn relay_lease_rides_out_lost_health_and_a_lapse_keeps_queued_frames() {
    // Run F: the relaying RRLS had 16 HEALTH gaps of 2-5 s in 80 s; 14 were
    // under 4 s. Each lapsed the 2 s lease and cleared the relay queue.
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.incoming(true, &health(1, 0, false), 0);
    rr.av_bay_heard = Some(3_500);
    rr.tick(3_500);
    assert!(rr.active(3_500), "3.5 s without HEALTH keeps the relay");
    rr.incoming(true, &encode(UP_DATA, b"relayed command"), 3_900);
    assert!(
        rr.queue
            .iter()
            .any(|q| kind_of(&q.frame.bytes) == Some(AV_BAY_DATA))
    );
    rr.tick(4_050);
    assert!(!rr.active(4_050), "the relay lease is 4 s");
    assert!(
        rr.queue
            .iter()
            .any(|q| kind_of(&q.frame.bytes) == Some(AV_BAY_DATA)),
        "a lapse stops admission but keeps frames already queued"
    );
    rr.incoming(true, &encode(UP_DATA, b"late"), 4_060);
    assert_eq!(
        rr.queue
            .iter()
            .filter(|q| kind_of(&q.frame.bytes) == Some(AV_BAY_DATA))
            .count(),
        1,
        "nothing new is admitted after the lapse"
    );
    // Direct HEALTH still ends the relay and drops queued uplink at once.
    rr.incoming(true, &health(1, 1, true), 4_100);
    assert!(
        !rr.queue
            .iter()
            .any(|q| kind_of(&q.frame.bytes) == Some(AV_BAY_DATA))
    );
}
#[test]
fn relaying_primary_repeats_each_health_once() {
    let mut p = Mesh::new(Role::Primary, 1);
    let healths = |p: &mut Mesh, now| {
        let mut out = Vec::new();
        while let Some(frame) = p.pop(now) {
            if let Some((HEALTH, body)) = decode(&frame.bytes) {
                out.push(body.to_vec());
            }
        }
        out
    };
    p.tick(0);
    assert_eq!(healths(&mut p, 0).len(), 1);
    p.tick(250);
    assert!(healths(&mut p, 250).is_empty(), "no repeat while direct");
    p.tick(3_000);
    assert!(p.fallback, "relay requested");
    let first = healths(&mut p, 3_000);
    assert_eq!(first.len(), 1);
    p.tick(3_100);
    assert!(healths(&mut p, 3_100).is_empty());
    p.tick(3_250);
    assert_eq!(
        healths(&mut p, 3_250),
        first,
        "same session and sequence, 250 ms later"
    );
    p.tick(3_400);
    assert!(healths(&mut p, 3_400).is_empty(), "one repeat per HEALTH");
    p.tick(3_500);
    let next = healths(&mut p, 3_500);
    assert_eq!(next.len(), 1);
    assert_ne!(next, first, "the sequence still advances once per 500 ms");
}
#[test]
fn command_proxy_transport_outlasts_lost_health_frames() {
    // A relaying RRLS loses most primary HEALTH frames to hidden-node
    // collisions; a 2 s gap must not disconnect its paired control link.
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.incoming(true, &health(7, 1, false), 1_000);
    assert!(rr.command_proxy_transport(1_500).is_some());
    let view = rr
        .command_proxy_transport(4_000)
        .expect("3 s without HEALTH is not a disconnect");
    // The primary has sent 6 or 7 more HEALTH frames; the estimate trails it.
    assert_eq!(view.sequence, 1 + 4);
    assert!(
        rr.command_proxy_transport(8_000).is_none(),
        "7 s without HEALTH is"
    );
}
#[test]
fn unproven_s5_relay_pacing_is_reported_to_the_operator() {
    // Without a modem readback the relay paces for S5=10: 18% of the profile.
    let cap = crate::comms::rfd_modem::link_share_cap_percent(64_000, 30_000, 10);
    assert_eq!(cap, Some(18));
    let warning = relay_pacing_warning(cap, None).expect("unproven pacing is reported");
    assert!(
        warning.contains("unproven-S5") && warning.contains("18%"),
        "{warning}"
    );
    assert!(relay_pacing_warning(cap, Some(10)).is_some_and(|w| w.contains("GLOBAL_RETRIES=10")));
    // A proven S5=1 fits the profile: no cap, no warning.
    assert_eq!(
        crate::comms::rfd_modem::link_share_cap_percent(64_000, 30_000, 1),
        None
    );
    assert_eq!(relay_pacing_warning(None, Some(1)), None);
}
#[test]
fn relayed_downlink_state_survives_capacity_gaps_but_uplink_controls_keep_250_ms() {
    // Downlink reliable state and receipts (board readbacks, FLIGHT_STATE,
    // ACKs) are only useful if they arrive; a late copy is superseded by
    // the next one, never harmful. They keep the 1.5 s relay lifetime of
    // sparse telemetry, so a relay capacity gap longer than 250 ms no
    // longer drops exactly the safety-relevant frames while bulk survives.
    // An uplink control relayed to the AV bay keeps 250 ms: the station
    // retransmits it every 250 ms, so a stale copy is never needed.
    crate::telemetry_schema::initialize().unwrap();
    let wire = |name: &str, size: usize, sender: &str, to: &str| {
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint(to)],
            sender,
            0,
            vec![0; size].into(),
        )
        .unwrap();
        sedsnet::wire_format::pack_packet(&packet).to_vec()
    };
    for (name, size, age, survives) in [
        ("BOARD_STATE_STATUS", 40, 251, true),
        ("BOARD_STATE_STATUS", 40, 1_499, true),
        ("BOARD_STATE_STATUS", 40, 1_501, false),
        ("FLIGHT_STATE", 1, 1_499, true),
        ("BATTERY_VOLTAGE", 4, 1_499, true),
        ("BATTERY_VOLTAGE", 4, 1_501, false),
    ] {
        let mut relay = Mesh::new(Role::Rrls, 2);
        relay.incoming(true, &health(1, 0, false), 0);
        relay.incoming(false, &wire(name, size, "RF", "GROUND_STATION"), 0);
        assert_eq!(
            relay.pop(age).is_some(),
            survives,
            "downlink {name} age {age}"
        );
        assert_eq!(relay.dropped, u64::from(!survives));
        assert!(relay.queue.is_empty() && relay.bytes == 0);
    }
    // Uplink: a station FLIGHT_COMMAND relayed to the AV bay.
    for (age, survives) in [(249, true), (251, false)] {
        let mut relay = Mesh::new(Role::Rrls, 2);
        relay.incoming(true, &health(1, 0, false), 0);
        relay.incoming(
            false,
            &wire("BATTERY_VOLTAGE", 4, "RF", "GROUND_STATION"),
            0,
        );
        assert!(relay.pop(0).is_some(), "the RRLS hears the AV bay");
        relay.incoming(
            true,
            &encode(
                UP_DATA,
                &wire("FLIGHT_COMMAND", 1, "GS", "FLIGHT_CONTROLLER"),
            ),
            0,
        );
        assert_eq!(
            relay.pop(age).is_some(),
            survives,
            "uplink FLIGHT_COMMAND age {age}"
        );
    }
    // Board state queued after bulk still leaves first.
    let mut relay = Mesh::new(Role::Rrls, 2);
    relay.incoming(true, &health(1, 0, false), 0);
    relay.incoming(
        false,
        &wire("BATTERY_VOLTAGE", 4, "RF", "GROUND_STATION"),
        0,
    );
    relay.incoming(
        false,
        &wire("BOARD_STATE_STATUS", 40, "RF", "GROUND_STATION"),
        10,
    );
    let first = relay.pop(400).expect("a frame after a 400 ms gap");
    let (_, body) = decode(&first.bytes).unwrap();
    assert_eq!(
        sedsnet::wire_format::peek_frame_info(body)
            .unwrap()
            .envelope
            .ty,
        crate::telemetry_schema::data_type("BOARD_STATE_STATUS")
    );
}

#[test]
fn an_unconfirmed_abort_takes_the_direct_path_back_at_the_first_direct_frame() {
    // After a 4 s cut the primary asked for the relay; with no RRLS on the
    // air the Abort's copies stopped until RESTORE_MS of continuous direct
    // frames. An unconfirmed Abort leaves the relay at the first direct frame.
    let mut p = Mesh::new(Role::Primary, 1);
    p.tick(0);
    p.tick(3_000);
    assert!(p.fallback, "relay requested");
    p.direct(3_100);
    p.tick(3_100);
    assert!(
        p.fallback,
        "without an owed Abort the restore waits for RESTORE_MS"
    );
    p.abort_owed_for_test = true;
    p.direct(3_200);
    p.tick(3_200);
    assert!(!p.fallback, "an owed Abort goes direct at once");
}
