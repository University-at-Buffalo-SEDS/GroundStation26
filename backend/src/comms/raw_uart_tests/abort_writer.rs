//! Abort handling on bundles, the recovery wrapper, the writer and RRLS air turns.

use super::*;

/// A compact bundle leaves as one UART frame in one RR AV_BAY_DATA
/// envelope (1 B once, not per SDK frame), and rebuilds every frame.
#[test]
#[cfg(target_os = "linux")]
fn a_compact_bundle_is_one_rr_envelope_and_one_uart_frame() {
    const CHILD: &str = "GS_COMPACT_BUNDLE_RR_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::a_compact_bundle_is_one_rr_envelope_and_one_uart_frame";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_SIMULATED_SERIAL_PTY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                ts,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let frames: Vec<Vec<u8>> = (0..3u64)
        .map(|i| pack("HEARTBEAT", "HEART_BEAT", 1_000 + i, &[]))
        .collect();
    let refs: Vec<(u8, &[u8])> = frames.iter().map(|f| (255u8, &f[..])).collect();
    assert!(is_radio_bundle(&refs));
    let abort = pack("ABORT", "ABORT", 1, b"SEDS_MANUAL_ABORT_V1:K");
    assert!(
        !is_radio_bundle(&[(255, &frames[0][..]), (255, &abort[..])]),
        "ABORT stays standalone"
    );
    assert!(
        !is_radio_bundle(&[(255, &abort[..])]),
        "a lone ABORT stays canonical"
    );
    // A lone frame becomes a one-record bundle only when that is smaller
    // (contracts with node-table targets, e.g. ACKs: SDK test
    // node_table_indices_round_trip_and_shrink_acks). A HEARTBEAT is not.
    sedsnet::wire_bundle::set_node_table(&crate::types::SEDS_NODE_TABLE);
    assert!(!single_radio_bundle_smaller(255, &frames[0]));
    assert!(!is_radio_bundle(&refs[..1]));
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(1)).unwrap();
    let (mut uart, _mesh, _) = recovery_uart_fixture(port);
    uart.send_tracked(&refs, &[]).expect("bundle write");
    let mut header = [0u8; 4];
    peer.read_exact(&mut header).unwrap();
    assert_eq!(
        &header[..2],
        &[RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1]
    );
    let len = u16::from_le_bytes([header[2], header[3]]) as usize;
    let mut body = vec![0; len];
    peer.read_exact(&mut body).unwrap();
    let (kind, inner) = crate::rrls::decode(&body).expect("a valid RR envelope");
    assert_eq!(kind, 5, "one AV_BAY_DATA envelope");
    assert_eq!(
        sedsnet::wire_bundle::unpack_bundle_frames(inner).unwrap(),
        frames
    );
    let legacy: usize = frames.iter().map(|f| f.len() + 1 + 4).sum();
    assert!(
        len + 4 < legacy,
        "bundle {} B vs {legacy} B as single frames",
        len + 4
    );
    let mut probe = [0u8; 1];
    peer.set_timeout(Duration::from_millis(50)).unwrap();
    assert!(peer.read_exact(&mut probe).is_err(), "nothing else written");
}
/// The primary's AV-bay radio is a RecoveryRadio around this UART. It
/// used to answer the trait defaults (no Abort pair, no bundle
/// followers), so on hardware an ABORT left without its FLIGHT_STATE=15
/// and every bundle-class frame went alone. Through the wrapper the pair
/// is one write and bundles are sized as the UART sizes them.
#[test]
#[cfg(target_os = "linux")]
fn the_recovery_radio_wrapper_keeps_the_abort_pair_and_bundles() {
    const CHILD: &str = "GS_WRAPPED_PAIR_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::the_recovery_radio_wrapper_keeps_the_abort_pair_and_bundles";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_SIMULATED_SERIAL_PTY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                ts,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
    let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
    let heartbeat = pack("HEARTBEAT", "HEART_BEAT", 1_000, &[]);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(200)).unwrap();
    let (uart, _mesh, _) = recovery_uart_fixture(port);
    let expected_bundle = uart.bundle_frame_len(255, &heartbeat, Some((255, &heartbeat)));
    assert!(expected_bundle.is_some() && uart.supports_abort_pair());
    let config = crate::comms_config::CommsLinkConfig::Serial {
        serial: crate::comms_config::SerialLinkConfig {
            hardware_flow_control: false,
            rfd_profile: None,
            port: "/wrapped-uart-for-test".into(),
            baud_rate: 115200,
            protocol: SerialProtocol::RawUart,
        },
    };
    let radio = crate::rrls_radio::RecoveryRadio::from_open(config, Box::new(uart)).unwrap();
    let mut writer = radio.try_clone_tx().unwrap().unwrap();
    assert!(radio.supports_abort_pair() && writer.supports_abort_pair());
    assert_eq!(
        writer.bundle_frame_len(255, &heartbeat, Some((255, &heartbeat))),
        expected_bundle
    );
    assert_eq!(
        writer.bundle_frame_len(255, &abort, None),
        None,
        "ABORT never bundles"
    );
    writer
        .send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
        .expect("the pair through the wrapper");
    let mut written = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(n) = peer.read(&mut buf) {
        if n == 0 {
            break;
        }
        written.extend_from_slice(&buf[..n]);
    }
    let contains = |frame: &[u8]| written.windows(frame.len()).any(|w| w == frame);
    assert!(
        contains(&abort) && contains(&state),
        "ABORT and FLIGHT_STATE=15 in one write"
    );
}
/// A listening RRLS's Abort egress admits the ABORT but not its
/// FLIGHT_STATE=15 (the RRLS is not the network-variable authority). Its
/// radio is also a RecoveryRadio, so it now offers the Abort pair: the
/// ABORT must still go, alone, as it did unpaired. (The pair returned
/// without writing either frame while reporting both complete.)
#[test]
#[cfg(target_os = "linux")]
fn a_listening_rrls_sends_its_abort_when_the_pair_follower_is_declined() {
    const CHILD: &str = "GS_RRLS_PAIR_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::a_listening_rrls_sends_its_abort_when_the_pair_follower_is_declined";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_SIMULATED_SERIAL_PTY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str, endpoint: &str, ts: u64, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                ts,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
    let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(200)).unwrap();
    let (mut uart, _primary, _) = recovery_uart_fixture(port);
    let mut rrls = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    let now = rrls.now();
    rrls.open_abort_egress(now);
    assert!(
        rrls.local_tx(false, &abort, now).is_some() && rrls.local_tx(false, &state, now).is_none()
    );
    uart.recovery = Some(Arc::new(Mutex::new(rrls)));
    assert!(uart.supports_abort_pair());
    uart.send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
        .expect("the ABORT goes");
    let mut written = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(n) = peer.read(&mut buf) {
        if n == 0 {
            break;
        }
        written.extend_from_slice(&buf[..n]);
    }
    let contains = |frame: &[u8]| written.windows(frame.len()).any(|w| w == frame);
    assert!(contains(&abort), "the ABORT is on the wire");
    assert!(
        !contains(&state),
        "FLIGHT_STATE=15 stays off a listening RRLS's air"
    );
}
/// Through the real writer: an Abort's first copy goes mid-turn, its
/// re-send waits while RF holds the air, a new Abort still goes at once,
/// and with RF silent the re-send leaves within its small jitter.
#[test]
#[cfg(target_os = "linux")]
fn the_writer_sends_an_abort_resend_in_the_gap_and_a_new_abort_at_once() {
    const CHILD: &str = "GS_TURN_ABORT_RESEND_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::the_writer_sends_an_abort_resend_in_the_gap_and_a_new_abort_at_once";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_SIMULATED_SERIAL_PTY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let abort = |stamp: u64| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("ABORT")],
                "GS",
                stamp,
                std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let now = mesh.lock().unwrap().now();
    mesh.lock()
        .unwrap()
        .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
    let first = abort(1);
    note_air_rx_now();
    uart.send_data_with_priority(&first, 255)
        .expect("the first copy goes at once");
    // RF holds the air: the SDK's re-send of the same packet waits.
    for _ in 0..5 {
        note_air_rx_now();
        assert!(
            uart.send_data_with_priority(&first, 255).is_err(),
            "a re-send waits for the station's gap"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // A new Abort is never held.
    note_air_rx_now();
    uart.send_data_with_priority(&abort(2), 255)
        .expect("a new Abort goes at once");
    // RF silent past the free-run time: no turn to wait for.
    std::thread::sleep(Duration::from_millis(
        rfd_capacity::TURN_FREE_RUN_SILENCE_MS + 50,
    ));
    let start = Instant::now();
    while uart.send_data_with_priority(&first, 255).is_err() {
        assert!(
            start.elapsed() < Duration::from_millis(ABORT_RESEND_FREE_JITTER_MS + 30),
            "a re-send with RF silent waits only its jitter"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}
/// A new Abort waits only for bytes still on the wire. The modem's packet
/// gap after an earlier write, and the air-share debt of earlier writes,
/// are pacing models, not wire time: a host stall of 30 ms or more after
/// the first copy put the new Abort past the turn's burst window but
/// inside the 55 ms gap, and it was refused ("simulated UART wire is still
/// transmitting") with the wire long quiet. Simulation clock, no sleeps.
#[test]
#[cfg(target_os = "linux")]
fn a_new_abort_waits_only_for_bytes_still_on_the_wire() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_NEW_ABORT_WIRE_CHILD";
    const NAME: &str =
        "comms::raw_uart_tests::abort_writer::a_new_abort_waits_only_for_bytes_still_on_the_wire";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-new-abort-wire-{}.clock", std::process::id()));
        std::fs::write(&clock, "30000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(clock);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let set_clock = |now: u64| std::fs::write(&clock, now.to_string()).unwrap();
    let abort = |stamp: u64| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("ABORT"),
                &[crate::telemetry_schema::endpoint("ABORT")],
                "GS",
                stamp,
                std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let mut drain = move || {
        let mut buf = [0u8; 4096];
        let mut total = 0;
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    };
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    mesh.lock()
        .unwrap()
        .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", 30_000);

    // RF holds the air. The first copy goes at once.
    note_air_rx_now();
    uart.send_data_with_priority(&abort(1), 255)
        .expect("the first copy goes at once");
    assert!(drain() > 0, "the first copy is on the wire");
    // 40 ms later (a host stall): past the turn's 30 ms burst window,
    // inside the 55 ms packet gap, the wire quiet since about 30 006.
    set_clock(30_040);
    note_air_rx_now();
    uart.send_data_with_priority(&abort(2), 255)
        .expect("a new Abort is not held by the packet gap");
    assert!(drain() > 0, "the new Abort is on the wire");

    // RF silent past the free-run time: per-frame air-share pacing. An
    // earlier large write is still on the wire (about 35 ms at 115200
    // baud) and leaves air debt well past the critical loan's reach.
    {
        let mut state = uart.write_lock.lock().unwrap();
        state.wire.committed(32_000, 400, 115_200);
        let cap = state.radio_capacity.as_mut().unwrap();
        // 4 KiB of earlier air: about 0.5 s of debt at 64 kbit/s.
        cap.committed(Instant::now(), Some(32_000), 4096);
        assert!(
            !cap.ready_for(Instant::now(), Some(32_030), true),
            "the air debt holds ordinary frames"
        );
    }
    // Bytes really still on the wire hold even a new Abort.
    set_clock(32_001);
    assert!(
        uart.send_data_with_priority(&abort(3), 255).is_err(),
        "a new Abort waits for bytes still on the wire"
    );
    // The wire done (within its 10 ms lookahead), the air debt is not wire time.
    set_clock(32_030);
    uart.send_data_with_priority(&abort(3), 255)
        .expect("a new Abort is not held by air-share debt");
    assert!(drain() > 0, "the new Abort is on the wire");
}
/// The same new Abort on two links goes at once on each: one link's
/// write of the packet must not make the other link's first copy a
/// re-send (held for the gap or paced). A re-send on either link is
/// still held while RF holds the air. Simulation clock, no sleeps.
#[test]
#[cfg(target_os = "linux")]
fn the_same_new_abort_goes_at_once_on_each_link() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_NEW_ABORT_TWO_LINKS_CHILD";
    const NAME: &str =
        "comms::raw_uart_tests::abort_writer::the_same_new_abort_goes_at_once_on_each_link";
    if std::env::var_os(CHILD).is_none() {
        let clock = std::env::temp_dir().join(format!(
            "gs-new-abort-two-links-{}.clock",
            std::process::id()
        ));
        std::fs::write(&clock, "30000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(clock);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let set_clock = |now: u64| std::fs::write(&clock, now.to_string()).unwrap();
    let abort = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("ABORT"),
            &[crate::telemetry_schema::endpoint("ABORT")],
            "GS",
            1,
            std::sync::Arc::from(&b"SEDS_MANUAL_ABORT_V1:K"[..]),
        )
        .unwrap(),
    )
    .to_vec();
    let link = || {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_millis(1)).unwrap();
        let (mut uart, mesh, _) = recovery_uart_fixture(port);
        {
            let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
            capacity.enable_turn_gate();
            uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
        }
        uart.enable_radio_capacity_control();
        mesh.lock()
            .unwrap()
            .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", 30_000);
        (uart, peer, mesh)
    };
    let drain = |peer: &mut serialport::TTYPort| {
        let mut buf = [0u8; 4096];
        let mut total = 0;
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            total += n;
        }
        total
    };
    let (mut a, mut peer_a, _mesh_a) = link();
    let (mut b, mut peer_b, _mesh_b) = link();

    // RF holds the air throughout.
    note_air_rx_now();
    a.send_data_with_priority(&abort, 255)
        .expect("the Abort goes at once on link A");
    assert!(drain(&mut peer_a) > 0, "the Abort is on link A's wire");
    // A host stall later, RF still on air: link B's first copy of the same
    // packet is a new Abort there, not a re-send held for the gap.
    set_clock(30_040);
    note_air_rx_now();
    b.send_data_with_priority(&abort, 255)
        .expect("the same Abort goes at once on link B");
    assert!(drain(&mut peer_b) > 0, "the Abort is on link B's wire");
    // Real re-sends on either link still wait for the station's gap.
    set_clock(30_045);
    note_air_rx_now();
    assert!(
        a.send_data_with_priority(&abort, 255).is_err(),
        "a re-send on link A waits for the gap"
    );
    assert!(
        b.send_data_with_priority(&abort, 255).is_err(),
        "a re-send on link B waits for the gap"
    );
    assert_eq!(
        drain(&mut peer_a) + drain(&mut peer_b),
        0,
        "no re-send reached either wire"
    );
}
/// R30: an ABORT written out of turn (inside RF's burst) went alone, and
/// its FLIGHT_STATE=15 then waited for the next gap the station heard
/// (+256 ms, +292 ms). The Abort's FLIGHT_STATE write must leave with it
/// or right after it, never held for a turn, at the priority the SDK
/// hands it (managed variables are network control, 254).
#[test]
#[cfg(target_os = "linux")]
fn an_out_of_turn_abort_is_followed_at_once_by_its_flight_state() {
    const CHILD: &str = "GS_TURN_ABORT_STATE_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::an_out_of_turn_abort_is_followed_at_once_by_its_flight_state";
    if std::env::var_os(CHILD).is_none() {
        for priority in ["254", "255"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, priority)
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .env_remove("GS_SIMULATED_SERIAL_PTY")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "priority {priority}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let state_priority: u8 = std::env::var(CHILD).unwrap().parse().unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str, endpoint: &str, stamp: u64, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                stamp,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let now = mesh.lock().unwrap().now();
    mesh.lock()
        .unwrap()
        .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
    let abort = pack("ABORT", "ABORT", 1, b"SEDS_MANUAL_ABORT_V1:K");
    let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 1, &[15]);
    // RF holds the air: an ordinary frame would wait for the gap.
    note_air_rx_now();
    uart.send_data_with_priority(&abort, 255)
        .expect("the ABORT goes at once");
    note_air_rx_now();
    let start = Instant::now();
    let mut sent = uart.send_data_with_priority(&state, state_priority).is_ok();
    while !sent && start.elapsed() < Duration::from_millis(5) {
        note_air_rx_now();
        std::thread::sleep(Duration::from_millis(1));
        sent = uart.send_data_with_priority(&state, state_priority).is_ok();
    }
    assert!(
        sent,
        "the Abort's FLIGHT_STATE=15 at priority {state_priority} waited for a turn"
    );
}
/// A standby RRLS's HOST_CONTROL (observe refresh, discovery) waits for
/// 20 ms of quiet air, at most 200 ms (rrls-txgap root cause: sent blind,
/// most met GS or RF air and were lost). Wall time: no simulation clock.
#[test]
#[cfg(target_os = "linux")]
fn a_standby_rrls_sends_host_control_in_quiet_air_within_a_bound() {
    const CHILD: &str = "GS_TURN_RRLS_HOST_CONTROL_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::a_standby_rrls_sends_host_control_in_quiet_air_within_a_bound";
    if std::env::var_os(CHILD).is_none() {
        for variant in ["chatty", "quiet"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, variant)
                .env_remove("GS_RADIO_TURN_TAKING")
                .env_remove("GS_SIM_CLOCK_FILE")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{variant}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let chatty = std::env::var(CHILD).unwrap() == "chatty";
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let mesh = Arc::new(Mutex::new(crate::rrls::Mesh::new(
        crate::rrls::Role::Rrls,
        1,
    )));
    let mut uart = UartComms::test_mesh_pty(port, mesh.clone());
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    crate::rrls::set_takeover_for_test(false);
    let mut payload = vec![0; 132];
    payload[..4].copy_from_slice(b"CP\x01\x00");
    {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        assert!(mesh.queue_command_proxy(&payload, now));
    }
    let start = Instant::now();
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    let sent = loop {
        // GS or RF bytes heard every 5 ms (chatty), or none after 50 ms.
        if chatty || start.elapsed() < Duration::from_millis(50) {
            note_air_rx_now();
        }
        uart.flush_recovery_output(0).unwrap();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        if out.windows(5).any(|w| {
            w[..2] == [RAW_UART_COMMAND_SYNC_0, RAW_UART_COMMAND_SYNC_1]
                && crate::rrls::kind_of(&w[4..]) == Some(11)
        }) {
            break start.elapsed();
        }
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "HOST_CONTROL never sent"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    if chatty {
        assert!(
            sent >= Duration::from_millis(195),
            "waited only {sent:?} on busy air"
        );
        assert!(
            sent <= Duration::from_millis(300),
            "bounded wait, sent at {sent:?}"
        );
    } else {
        assert!(
            sent >= Duration::from_millis(65),
            "sent {sent:?}: before 20 ms of quiet air"
        );
        assert!(
            sent <= Duration::from_millis(150),
            "sent {sent:?}: quiet air must not wait for the bound"
        );
    }
}
/// An RRLS keeps its own pacing while it relays (its own frames only wait,
/// at most 200 ms, for quiet air), but during a takeover it transmits
/// AV-bay traffic itself and takes the station's air turns.
#[test]
#[cfg(target_os = "linux")]
fn an_rrls_takes_air_turns_only_while_it_has_taken_over_the_av_bay() {
    const CHILD: &str = "GS_TURN_RRLS_TAKEOVER_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_writer::an_rrls_takes_air_turns_only_while_it_has_taken_over_the_av_bay";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_RADIO_TURN_TAKING")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let packet = |name: &str| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "GS",
                1,
                std::sync::Arc::from([1u8]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let ordinary = packet("FLIGHT_STATE");
    let abort = packet("ABORT");
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 1);
    let mut uart = UartComms::test_mesh_pty(port, Arc::new(Mutex::new(mesh)));
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let tuple = |uart: &UartComms| {
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .turn_flags()
    };
    // The profile tuple declares the cadence either way: relaying and
    // takeover negotiate the same budget with RF.
    let declared = tuple(&uart);
    assert_eq!(
        declared,
        crate::rrls::budget_negotiation::Profile::TURN_CADENCE
    );
    // Wall time throughout (no simulation clock in this child).
    let step = |uart: &UartComms, takeover: bool| {
        // The AV bay transmits without a gap.
        note_air_rx_now();
        crate::rrls::set_takeover_for_test(takeover);
        (
            uart.transmit_ready_for(16, &ordinary),
            uart.transmit_ready_for(16, &abort),
        )
    };
    // Relaying (standby): its own frames wait for quiet air, at most
    // 200 ms; ABORT never waits.
    let held = Instant::now();
    let waited = loop {
        let (own, abort) = step(&uart, false);
        assert!(abort, "ABORT is never held");
        if own {
            break held.elapsed();
        }
        assert!(
            held.elapsed() < Duration::from_millis(400),
            "own frame held past its bound"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(
        waited >= Duration::from_millis(195),
        "own frames wait for quiet air: {waited:?}"
    );
    for _ in 0..200 {
        assert_eq!(
            step(&uart, true),
            (false, true),
            "in takeover: ordinary frames wait for the gap, ABORT never"
        );
    }
    assert_eq!(tuple(&uart), declared);
    // Hand-back: relaying again; quiet air sends at once.
    assert_eq!(step(&uart, false).1, true);
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        uart.transmit_ready_for(16, &ordinary),
        "20 ms of quiet air: {}",
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .hold_detail(Instant::now(), crate::simulation_clock_ms())
    );
    crate::rrls::set_takeover_for_test(false);
}
/// Radio FEC on the locked grid: two bundles written in the station's window
/// complete a k = 2 block; its repair waits for the end of the window and
/// goes there in the same RR envelope as the data, and the repair rebuilds
/// either bundle. A window with no room left gets no repair: it is dropped,
/// never carried into the next turn. Simulation clock, no sleeps.
#[test]
#[cfg(target_os = "linux")]
fn fec_repairs_go_at_the_end_of_the_station_window() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_FEC_WINDOW_END_CHILD";
    const NAME: &str =
        "comms::raw_uart_tests::abort_writer::fec_repairs_go_at_the_end_of_the_station_window";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-fec-window-end-{}.clock", std::process::id()));
        std::fs::write(&clock, "30000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
            .env_remove("GS_RADIO_TURN_TAKING")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(clock);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use crate::comms::slot_grid::{SlotOwner, lock_grid_for_test};
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let set_clock = |now: u64| std::fs::write(&clock, now.to_string()).unwrap();
    // The station router with the radio side on FecParams::RADIO.
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    let side = router.add_side_packed_with_options(
        "rocket_comms",
        |_| Ok(()),
        sedsnet::router::RouterSideOptions::default()
            .with_small_packet_transport(crate::RADIO_SIDE_MAX_FRAME_BYTES)
            .with_fec(sedsnet::fec::FecParams::RADIO),
    );
    crate::telemetry_task::set_network_time_router(router.clone());
    crate::comms::slot_grid::set_radio_side(side);
    let pack = |ts: u64| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("HEARTBEAT"),
                &[crate::telemetry_schema::endpoint("HEART_BEAT")],
                "GS",
                ts,
                std::sync::Arc::from(&[][..]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(5)).unwrap();
    // The RR payloads of every UART frame written since the last read.
    let mut read_payloads = move || {
        let mut bytes = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        let mut out = Vec::new();
        let mut at = 0;
        while at + 4 <= bytes.len() {
            let len = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
            let body = &bytes[at + 4..at + 4 + len];
            let (kind, inner) = crate::rrls::decode(body).expect("an RR envelope");
            if kind == 5 {
                out.push(inner.to_vec());
            }
            at += 4 + len;
        }
        out
    };
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    mesh.lock()
        .unwrap()
        .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", 30_000);
    uart.set_side_id(side);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16)
            .with_turn_period(200)
            .with_turn_quiet_from_serial_break(10);
        capacity.enable_turn_gate();
        capacity.set_turn_slot_owner(Some(SlotOwner::Station));
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    // Simulation ms 30_000 is a turn boundary on the locked grid.
    lock_grid_for_test(Some((30_000, 0)));
    let bundle = |first: u64| {
        let frames: Vec<Vec<u8>> = (0..2).map(|i| pack(first + i)).collect();
        let refs: Vec<(u8, &[u8])> = frames.iter().map(|f| (255u8, &f[..])).collect();
        assert!(is_radio_bundle(&refs));
        (frames.clone(), refs.len())
    };
    // Writes the bundle at the first ms from `*now` the writer takes it.
    let send_bundle = |uart: &mut UartComms, first: u64, now: &mut u64| {
        let (frames, _) = bundle(first);
        let refs: Vec<(u8, &[u8])> = frames.iter().map(|f| (255u8, &f[..])).collect();
        loop {
            set_clock(*now);
            match uart.send_tracked(&refs, &[]) {
                Ok(()) => return,
                Err(_) => {}
            }
            *now += 1;
            assert!(*now < 30_140, "the bundle goes early in the window");
        }
    };
    let mut written = Vec::new();
    let mut now = 30_106;
    send_bundle(&mut uart, 1_000, &mut now);
    written.extend(read_payloads());
    send_bundle(&mut uart, 2_000, &mut now);
    written.extend(read_payloads());
    assert_eq!(written.len(), 2, "two bundles in the window");
    assert!(
        written.iter().all(|w| !sedsnet::fec::is_repair(w)),
        "no repair right behind the data"
    );
    // The window's end: the held repair goes, once.
    let mut repairs = Vec::new();
    for now in now + 1..30_200 {
        set_clock(now);
        uart.service_fec_flush();
        repairs.extend(read_payloads());
    }
    assert_eq!(
        repairs.len(),
        1,
        "one repair for the block of two: {repairs:?}"
    );
    assert!(sedsnet::fec::is_repair(&repairs[0]));
    // It rebuilds either bundle from the other.
    for lost in 0..2 {
        let mut decoder = sedsnet::fec::FecDecoder::new(0);
        decoder.accept_source(&written[1 - lost]);
        let mut rebuilt = Vec::new();
        decoder.accept_repair(&repairs[0], |frame| rebuilt.push(frame.to_vec()));
        assert_eq!(
            rebuilt,
            vec![written[lost].clone()],
            "bundle {lost} rebuilt"
        );
    }
    // A window the data fills: the data goes first; a repair goes only once,
    // after the last data write, and none is carried into the next turn.
    let mut at = 30_306;
    let mut sent = 0;
    let mut last_data = 0;
    let mut repair_writes = Vec::new();
    while at < 30_400 {
        set_clock(at);
        let frames: Vec<Vec<u8>> = (0..4).map(|i| pack(3_000 + at * 10 + i)).collect();
        let refs: Vec<(u8, &[u8])> = frames.iter().map(|f| (255u8, &f[..])).collect();
        if uart.send_tracked(&refs, &[]).is_ok() {
            sent += 1;
            last_data = at;
        }
        let _ = read_payloads();
        uart.service_fec_flush();
        if read_payloads().iter().any(|w| sedsnet::fec::is_repair(w)) {
            repair_writes.push(at);
        }
        at += 1;
    }
    assert!(sent >= 2, "{sent} bundles in the window");
    assert!(
        repair_writes.len() <= 1,
        "one repair write per turn: {repair_writes:?}"
    );
    // At the end of the window for the held repair: later data writes are
    // only ones still small enough to end inside the window behind it.
    assert!(
        repair_writes
            .iter()
            .all(|w| *w > 30_306 && *w + 12 >= last_data),
        "repairs at the window's end: {repair_writes:?}, last data at {last_data}"
    );
    // The next turn drops whatever the last one still held (the router's
    // clock is wall time here, so an overdue partial block may still close
    // at this window's end: that is a new repair, not a carried one).
    set_clock(30_500);
    uart.service_fec_flush();
    assert!(
        uart.write_lock.lock().unwrap().fec_held.is_empty(),
        "nothing carried into the next turn"
    );
    let status = crate::comms::radio_fec::COUNTERS
        .repairs_written
        .load(std::sync::atomic::Ordering::Relaxed)
        + crate::comms::radio_fec::COUNTERS
            .repairs_skipped
            .load(std::sync::atomic::Ordering::Relaxed);
    assert!(status >= 2, "every repair is written or counted as skipped");
    lock_grid_for_test(None);
}
