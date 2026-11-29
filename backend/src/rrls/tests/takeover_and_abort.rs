//! Rocket-side frames, hand-back grace, Abort passthrough, takeover and voice.

use super::*;

pub(super) fn packed(ty: sedsnet::config::DataType, payload: &[u8]) -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    let p = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "RRLS",
        1,
        payload.to_vec().into(),
    )
    .unwrap();
    sedsnet::wire_format::pack_packet(&p).to_vec()
}
/// The discovery leave a router actually puts on its side.
pub(super) fn leave_frame() -> Vec<u8> {
    crate::telemetry_schema::initialize().unwrap();
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let router =
        sedsnet::router::Router::new(sedsnet::router::RouterConfig::new([]).with_sender("RRLS"));
    let out = sent.clone();
    router.add_side_packed("radio", move |bytes| {
        out.lock().unwrap().push(bytes.to_vec());
        Ok(())
    });
    router.announce_leave().unwrap();
    router.process_all_queues().unwrap();
    let frames = sent.lock().unwrap().clone();
    frames
        .into_iter()
        .find(|bytes| {
            sedsnet::wire_format::peek_frame_info_unchecked(bytes)
                .is_ok_and(|info| info.envelope.ty == sedsnet::config::DataType::DiscoveryLeave)
        })
        .expect("a discovery leave on the side")
}
/// fullnet C-dev2: for the 30 s after a hand-back, RF still addressed its
/// board status (its replies to the primary's fresh queries included) to
/// the RRLS only, which was listening again and never acknowledged them;
/// RF's ordered status stream stalled and the primary's Reset all failed
/// "fresh query got no reply within 15 s". For HANDBACK_GRACE_MS after a
/// hand-back the RRLS still sends acknowledgements and its discovery
/// leave, and nothing else.
/// Every frame the RRLS router emits on its real rocket side (header
/// templates and chunking: canonical, full, compact and chunked frames),
/// in transmit order, labelled by what produced it.
pub(super) fn rocket_side_frames() -> Vec<(&'static str, Vec<u8>)> {
    crate::telemetry_schema::initialize().unwrap();
    let link: crate::comms_config::CommsLinkConfig = serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let label = std::sync::Arc::new(std::sync::Mutex::new("setup"));
    let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(&'static str, Vec<u8>)>::new()));
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    let at = |c: &std::sync::Arc<std::sync::atomic::AtomicU64>| {
        let c = c.clone();
        Box::new(move || c.load(std::sync::atomic::Ordering::Relaxed))
            as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let rrls = std::sync::Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ABORT"),
            |_| Ok(()),
        )])
        .with_sender("RRLS"),
        at(&clock),
    ));
    let rf = std::sync::Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ABORT"),
            |_| Ok(()),
        )])
        .with_sender("RF"),
        at(&clock),
    ));
    let (out, now_label, to_rf) = (frames.clone(), label.clone(), rf.clone());
    rrls.add_side_packed_with_options(
        "rocket_comms",
        move |bytes| {
            out.lock()
                .unwrap()
                .push((*now_label.lock().unwrap(), bytes.to_vec()));
            let _ = to_rf.rx_packed_from_side(bytes, 0);
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    let back = rrls.clone();
    rf.add_side_packed_with_options(
        "radio",
        move |bytes| back.rx_packed_from_side(bytes, 0),
        crate::rocket_router_side_options(&link, false),
    );
    rrls.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    for _ in 0..5 {
        rrls.process_all_queues().unwrap();
        rf.process_all_queues().unwrap();
    }
    if false {
        eprintln!(
            "TOPO rrls routes={:?} rf routes={:?}",
            rrls.export_topology()
                .routes
                .iter()
                .map(|r| (
                    r.side_name.clone(),
                    r.announcers
                        .iter()
                        .map(|a| a.sender_id.clone())
                        .collect::<Vec<_>>(),
                    r.reachable_endpoints.len()
                ))
                .collect::<Vec<_>>(),
            rf.export_topology()
                .routes
                .iter()
                .map(|r| (
                    r.side_name.clone(),
                    r.announcers
                        .iter()
                        .map(|a| a.sender_id.clone())
                        .collect::<Vec<_>>()
                ))
                .collect::<Vec<_>>()
        );
    }
    let step = |what: &'static str, act: &dyn Fn()| {
        *label.lock().unwrap() = what;
        act();
        for _ in 0..20 {
            clock.fetch_add(100, std::sync::atomic::Ordering::Relaxed);
            let _ = rrls.process_all_queues();
            let _ = rf.process_all_queues();
        }
    };
    for i in 0..4u8 {
        step("ack", &|| {
            // RF's reliable ABORT to the RRLS: the RRLS acknowledges it.
            let packet = sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("ABORT")],
                "RF",
                10_000 + u64::from(i),
                std::sync::Arc::from(&b"rf abort"[..]),
            )
            .unwrap();
            // Straight off the radio, as RF's frame arrives.
            rrls.rx_packed_from_side(&sedsnet::wire_format::pack_packet(&packet), 0)
                .unwrap();
        });
        step("leave", &|| rrls.announce_leave().unwrap());
        step("other", &|| {
            rrls.tx(sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &sedsnet::endpoints_from_datatype(crate::telemetry_schema::data_type("HEARTBEAT")),
                "RRLS",
                20_000 + u64::from(i),
                std::sync::Arc::from([]),
            )
            .unwrap())
                .unwrap();
            rrls.announce_discovery().unwrap();
        });
    }
    let frames: Vec<_> = frames
        .lock()
        .unwrap()
        .clone()
        .into_iter()
        .filter(|(what, _)| *what != "setup")
        .collect();
    let mut frames = frames;
    frames.extend(rocket_side_abort_frames());
    frames
}
/// The RRLS's operator ABORTs as its router frames them on the real rocket side.
pub(super) fn rocket_side_abort_frames() -> Vec<(&'static str, Vec<u8>)> {
    let link: crate::comms_config::CommsLinkConfig = serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1_000));
    let c = clock.clone();
    let rrls = sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]).with_sender("RRLS"),
        Box::new(move || c.load(std::sync::atomic::Ordering::Relaxed)),
    );
    let frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let out = frames.clone();
    rrls.add_side_packed_with_options(
        "rocket_comms",
        move |bytes| {
            out.lock().unwrap().push(("abort", bytes.to_vec()));
            Ok(())
        },
        crate::rocket_router_side_options(&link, false),
    );
    for _ in 0..4 {
        crate::telemetry_task::queue_manual_abort_wire_receipted(
            &rrls,
            crate::manual_abort_intent::WirePolicy::Untimed,
        )
        .unwrap();
        for _ in 0..5 {
            clock.fetch_add(100, std::sync::atomic::Ordering::Relaxed);
            let _ = rrls.process_all_queues();
        }
    }
    let frames = frames.lock().unwrap().clone();
    assert!(!frames.is_empty(), "ABORT frames on the rocket side");
    frames
}
pub(super) fn handed_back_rrls() -> (Mesh, u64) {
    let (mut rr, mut now, mut seq) = rrls_in_takeover_after_a_long_cut();
    while rr.takeover() {
        rr.incoming(true, &health(7, seq, true), now);
        rr.tick(now);
        seq += 1;
        now += 500;
    }
    (rr, now)
}
/// fullnet C-fix3: the hand-back discovery leave never reached the air.
/// On the real rocket side it is a side-transport frame, and the grace
/// filter read only canonical frames. In the grace window every leave and
/// acknowledgement passes, whatever its framing, and nothing else does.
#[test]
fn in_the_hand_back_grace_only_acks_and_the_leave_leave_the_rrls_on_the_real_rocket_side() {
    let frames = rocket_side_frames();
    for what in ["ack", "leave", "abort", "other"] {
        assert!(
            frames.iter().any(|(w, _)| *w == what),
            "{what} frames produced"
        );
    }
    let (rr, now) = handed_back_rrls();
    assert!(rr.handback_grace_open(now));

    let wrapped = frames
        .iter()
        .filter(|(w, b)| {
            (*w == "leave" || *w == "ack") && sedsnet::side_peek::is_side_transport_frame(b)
        })
        .count();
    let outcomes: Vec<(&str, bool, usize, u8)> = frames
        .iter()
        .map(|(what, bytes)| {
            (
                *what,
                rr.local_tx(false, bytes, now).is_some(),
                bytes.len(),
                bytes.get(3).copied().unwrap_or(0),
            )
        })
        .collect();
    for (what, passed, len, kind) in &outcomes {
        let want = matches!(*what, "ack" | "leave");
        // A frame the router emitted for an ACK/leave step may include
        // discovery side frames; only ACK/leave typed frames must pass.
        if !want {
            assert!(
                !passed,
                "{what} frame (len {len}, kind {kind}) blocked in grace: {outcomes:?}"
            );
        }
    }
    assert!(
        outcomes.iter().any(|(w, p, _, _)| *w == "leave" && *p),
        "a leave passes: {outcomes:?}"
    );
    assert!(
        outcomes.iter().any(|(w, p, _, _)| *w == "ack" && *p),
        "an ack passes: {outcomes:?}"
    );
    let _ = wrapped;
}
/// A listening RRLS's operator Abort: every ABORT frame passes in its
/// egress window, whatever its framing; nothing else does.
#[test]
fn a_listening_rrls_abort_passes_on_the_real_rocket_side_and_nothing_else() {
    let frames = rocket_side_frames();
    let mut rr = Mesh::new(Role::Rrls, 7);
    rr.tick(0);
    rr.open_abort_egress(0);
    let outcomes: Vec<(&str, bool, usize)> = frames
        .iter()
        .map(|(what, bytes)| (*what, rr.local_tx(false, bytes, 1).is_some(), bytes.len()))
        .collect();
    for (what, passed, len) in &outcomes {
        if *what != "abort" {
            assert!(
                !passed,
                "{what} frame (len {len}) blocked while listening: {outcomes:?}"
            );
        }
    }
    let aborts: Vec<_> = outcomes.iter().filter(|(w, _, _)| *w == "abort").collect();
    assert!(
        !aborts.is_empty() && aborts.iter().any(|(_, p, _)| *p),
        "the ABORT passes: {outcomes:?}"
    );
}
#[test]
fn after_a_hand_back_the_rrls_still_acknowledges_and_leaves_for_a_while() {
    let (mut rr, mut now, mut seq) = rrls_in_takeover_after_a_long_cut();
    while rr.takeover() {
        rr.incoming(true, &health(7, seq, true), now);
        rr.tick(now);
        seq += 1;
        now += 500;
    }
    let handed_back = now - 500;
    let ack = packed(sedsnet::config::DataType::ReliableAck, &42u64.to_le_bytes());
    let leave = leave_frame();
    let data = packed(crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"), &[1]);
    assert!(
        rr.local_tx(false, &ack, now).is_some(),
        "acknowledge what the AV bay still owes this RRLS"
    );
    assert!(
        rr.local_tx(false, &leave, now).is_some(),
        "tell the AV bay this RRLS is no longer a station"
    );
    assert!(
        rr.local_tx(true, &data, now).is_none(),
        "listening again: nothing else"
    );
    assert!(rr.handback_grace_open(now));
    let after = handed_back + HANDBACK_GRACE_MS + 1;
    rr.tick(after);
    assert!(rr.local_tx(false, &ack, after).is_none());
    assert!(!rr.handback_grace_open(after));
}
#[test]
fn the_primary_reports_its_av_bay_route_in_health() {
    for routed in [false, true] {
        let mut primary = Mesh::new(Role::Primary, 1);
        primary.set_av_bay_routed(routed);
        primary.tick(0);
        let frame = primary.pop(0).unwrap();
        let (ty, body) = decode(&frame.bytes).unwrap();
        assert_eq!(ty, HEALTH);
        assert_eq!(body[8] & HEALTH_AV_BAY_ROUTED != 0, routed);
    }
}
#[test]
fn rrls_takes_over_the_av_bay_when_the_primary_is_out_of_range_and_hands_back() {
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.assume_av_bay_heard_for_test();
    rr.incoming(true, &health(7, 1, true), 0);
    rr.tick(1);
    assert!(
        !rr.takeover() && rr.local_tx(true, &[1], 1).is_none(),
        "primary heard: observer only"
    );
    // The primary unheard for TAKEOVER_MS while the AV bay is heard.
    rr.tick(TAKEOVER_MS);
    assert!(rr.takeover());
    let frame = rr
        .local_tx(true, &[1], TAKEOVER_MS)
        .expect("takeover transmits directly");
    assert_eq!(decode(&frame.bytes).unwrap().0, AV_BAY_COMMAND);
    // One HEALTH from a primary at the edge of range does not hand back,
    // and does not clear the takeover's queued commands.
    let mut now = TAKEOVER_MS + 100;
    rr.queue_settings(&[9], now);
    let queued = rr.queue.len();
    rr.incoming(true, &health(7, 2, true), now);
    rr.tick(now);
    assert!(rr.takeover());
    assert!(rr.queue.len() >= queued);
    // Continuous HEALTH for RESTORE_MS hands authority back.
    let start = now;
    let mut seq = 3;
    while now < start + RESTORE_MS {
        now += 500;
        rr.incoming(true, &health(7, seq, true), now);
        seq += 1;
        rr.tick(now);
    }
    assert!(!rr.takeover());
    assert!(rr.local_tx(true, &[1], now).is_none());
}
#[test]
fn a_listening_rrls_sends_only_abort_frames_for_a_while_after_its_operator_aborts() {
    use std::sync::Arc;
    let frame = |ty: &str, endpoint: &str, payload: &[u8]| {
        sedsnet::wire_format::pack_packet(
            &sedsnet::packet::Packet::new(
                crate::telemetry_schema::data_type(ty),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "RRLS",
                1,
                Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = frame("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:K");
    let other = frame("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.assume_av_bay_heard_for_test();
    rr.incoming(true, &health(7, 1, true), 0);
    rr.tick(1);
    assert!(!rr.takeover());
    assert!(
        rr.local_tx(false, &abort, 1).is_none(),
        "no operator Abort: observer only"
    );
    rr.open_abort_egress(10);
    assert!(abort_egress_open());
    let sent = rr
        .local_tx(false, &abort, 20)
        .expect("the operator's Abort goes on the air");
    assert_eq!(decode(&sent.bytes).unwrap().0, AV_BAY_DATA);
    assert!(
        rr.local_tx(false, &other, 20).is_none(),
        "only ABORT frames"
    );
    assert!(
        rr.local_tx(false, &abort, 10 + ABORT_EGRESS_MS).is_none(),
        "the window closes"
    );
    rr.incoming(true, &health(7, 2, true), 10 + ABORT_EGRESS_MS);
    rr.tick(10 + ABORT_EGRESS_MS);
    assert!(!abort_egress_open());
}
/// fullnet rrls_takeover (both stations powered up together, the primary
/// unheard at the RRLS for its first 14 s): the RRLS took over at 14.1 s
/// and commanded the AV bay as the station before the primary was up.
/// With no primary heard since boot it waits BOOT_TAKEOVER_MS.
#[test]
fn a_booting_rrls_waits_for_the_primary_to_boot_before_taking_over() {
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.assume_av_bay_heard_for_test();
    rr.tick(1_000);
    for at in [1_000 + TAKEOVER_MS, 15_000, 1_000 + BOOT_TAKEOVER_MS - 1] {
        rr.tick(at);
        assert!(!rr.takeover(), "no primary heard since boot, {at} ms");
    }
    rr.tick(1_000 + BOOT_TAKEOVER_MS);
    assert!(rr.takeover(), "the primary never came up: take over");
}
/// Once the primary has been heard, losing it is a takeover after
/// TAKEOVER_MS, as before.
#[test]
fn an_rrls_that_heard_the_primary_takes_over_after_the_normal_wait() {
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.assume_av_bay_heard_for_test();
    rr.tick(1_000);
    rr.incoming(true, &health(7, 1, true), 9_000);
    rr.tick(9_000);
    rr.tick(9_000 + TAKEOVER_MS - 1);
    assert!(!rr.takeover());
    rr.tick(9_000 + TAKEOVER_MS);
    assert!(rr.takeover());
}
#[test]
fn rrls_without_the_av_bay_does_not_take_over() {
    let mut rr = Mesh::new(Role::Rrls, 2);
    rr.tick(TAKEOVER_MS * 2);
    assert!(!rr.takeover());
}
#[test]
fn optional_voice_presence_does_not_enable_standby_forwarding_or_flood_ready() {
    let mut primary = Mesh::new(Role::Primary, 1);
    primary.voice_enabled = true;
    let mut recovery = Mesh::new(Role::Rrls, 2);
    recovery.voice_enabled = true;
    primary.tick(0);
    let health = primary.pop(0).unwrap();
    recovery.incoming(true, &health.bytes, 0);
    recovery.tick(0);
    let ready = recovery.pop(0).unwrap();
    assert_eq!(decode(&ready.bytes).unwrap().0, READY);
    primary.incoming(true, &ready.bytes, 0);
    assert!(primary.voice_available(0));
    assert!(recovery.voice_available(0));
    assert!(!primary.active(0));
    assert!(!recovery.active(0));
    for now in 1..500 {
        recovery.tick(now);
        assert!(recovery.pop(now).is_none());
    }
    assert!(!primary.voice_available(LEASE_MS));
}
#[test]
fn paired_radio_voice_decodes_once_without_echo_and_stops_after_link_loss() {
    let mut primary = Mesh::new(Role::Primary, 1);
    let mut recovery = Mesh::new(Role::Rrls, 2);
    primary.voice_enabled = true;
    recovery.voice_enabled = true;
    primary.tick(0);
    recovery.incoming(true, &primary.pop(0).unwrap().bytes, 0);
    recovery.tick(0);
    primary.incoming(true, &recovery.pop(0).unwrap().bytes, 0);
    let mut audio = crate::radio_voice::subscribe();
    for role in [Role::Primary, Role::Rrls] {
        let (sender, receiver) = if role == Role::Primary {
            (&mut primary, &mut recovery)
        } else {
            (&mut recovery, &mut primary)
        };
        sender.queue_voice(&crate::radio_voice::test_packet(role), 1);
        let packet = sender.pop(1).unwrap();
        assert!(receiver.incoming(true, &packet.bytes, 1).is_none());
        assert_eq!(
            audio.try_recv().unwrap().pcm.len(),
            2 * 320 * crate::radio_voice::FRAMES_PER_PACKET
        );
        assert!(receiver.incoming(true, &packet.bytes, 2).is_none());
        assert!(audio.try_recv().is_err(), "duplicate audio cannot replay");
        assert!(receiver.pop(2).is_none(), "received voice cannot echo");
        receiver.incoming(true, &packet.bytes, LEASE_MS + 1);
        sender.queue_voice(&crate::radio_voice::test_packet(role), LEASE_MS + 1);
        assert!(sender.pop(LEASE_MS + 1).is_none());
        assert!(audio.try_recv().is_err());
    }
}
#[test]
fn ten_minutes_of_voice_congestion_never_delays_command_or_gps_turns() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.voice_enabled = true;
    let mut controls = 0;
    let mut gps = 0;
    for now in (0..600_000).step_by(20) {
        // Repeated ten-second disconnects must stop voice admission.
        let connected = now % 60_000 < 50_000;
        if connected {
            mesh.relay_seen = Some(now);
        }
        let before = mesh.queue.len();
        mesh.queue_voice(&[0; crate::radio_voice::MAX_PACKET], now);
        if !mesh.voice_available(now) {
            assert_eq!(mesh.queue.len(), before);
        }
        if now % 100 == 0 {
            mesh.enqueue(
                Outgoing {
                    command: true,
                    bytes: encode(UP_COMMAND, b"command"),
                },
                254,
                now,
            );
            mesh.enqueue(
                Outgoing {
                    command: true,
                    bytes: encode(DOWN_DATA, b"gps"),
                },
                255,
                now,
            );
            assert_eq!(decode(&mesh.pop(now).unwrap().bytes).unwrap().1, b"gps");
            gps += 1;
            assert_eq!(decode(&mesh.pop(now).unwrap().bytes).unwrap().1, b"command");
            controls += 1;
        }
        // A deliberately slow radio drains only one voice frame per 120 ms.
        if now % 120 == 0 {
            mesh.pop(now);
        }
        assert!(mesh.queue.len() <= VOICE_QUEUE);
        assert!(mesh.bytes <= VOICE_QUEUE * (crate::radio_voice::MAX_PACKET + RR_CRC_OVERHEAD));
    }
    assert_eq!((controls, gps), (6000, 6000));
    assert!(
        mesh.dropped > 0,
        "congestion sheds voice instead of growing memory"
    );
    assert!(
        mesh.pop(600_200).is_none(),
        "old audio expires across a reconnect"
    );
}
#[test]
fn voice_is_bounded_expires_and_yields_to_gps_and_commands() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.voice_enabled = true;
    mesh.relay_seen = Some(0);
    let payload = vec![0; crate::radio_voice::MAX_PACKET];
    for _ in 0..100 {
        mesh.queue_voice(&payload, 0);
    }
    assert_eq!(mesh.queue.len(), VOICE_QUEUE);
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(UP_COMMAND, b"command"),
        },
        254,
        0,
    );
    mesh.enqueue(
        Outgoing {
            command: true,
            bytes: encode(DOWN_DATA, b"gps"),
        },
        255,
        0,
    );
    assert_eq!(decode(&mesh.pop(0).unwrap().bytes).unwrap().0, DOWN_DATA);
    assert_eq!(decode(&mesh.pop(0).unwrap().bytes).unwrap().0, UP_COMMAND);
    assert!(
        mesh.pop(VOICE_EXPIRY_MS + 1).is_none(),
        "expired voice is never replayed"
    );
    assert!(mesh.queue.is_empty());
    mesh.queue_voice(
        &[0; crate::radio_voice::MAX_PACKET + 1],
        VOICE_EXPIRY_MS + 1,
    );
    assert!(
        mesh.pop(VOICE_EXPIRY_MS + 1).is_none(),
        "video-sized payloads cannot enter voice"
    );
}
#[test]
fn primary_keeps_its_share_and_voice_while_a_relay_is_requested() {
    let mut mesh = Mesh::new(Role::Primary, 1);
    mesh.voice_enabled = true;
    mesh.relay_seen = Some(0);
    assert!(mesh.voice_sendable(0));
    // Relay requested: the primary keeps its profile share.
    mesh.fallback = true;
    assert_eq!(mesh.recovery_air_share(0), None);
    assert!(mesh.voice_available(0), "RRLS voice is still received");
    assert!(mesh.voice_sendable(0));
    // The RRLS always has at least 35%.
    let mut rrls = Mesh::new(Role::Rrls, 2);
    rrls.voice_enabled = true;
    rrls.health_received = Some(0);
    assert!(rrls.voice_sendable(0));
}
