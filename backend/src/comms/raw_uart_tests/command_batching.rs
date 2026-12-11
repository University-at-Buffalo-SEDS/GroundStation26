//! Late commands joining open batches, relay siblings and command/receipt pairs.

use super::*;

#[test]
#[cfg(target_os = "linux")]
fn late_third_command_joins_only_the_open_bounded_uart_packet() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_LATE_THIRD_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::late_third_command_joins_only_the_open_bounded_uart_packet";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-late-third-{}.clock", std::process::id()));
        std::fs::write(&clock, "30000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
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
    let packets = [
        "FLIGHT_STATE",
        "AV_BAY_UNDERGLOW",
        "FLIGHT_BUZZER",
        "FLIGHT_COMMAND",
    ]
    .map(|name| {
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
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    {
        let mut state = uart.write_lock.lock().unwrap();
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16);
        capacity.committed(Instant::now(), Some(30000), 21);
        state.wire.committed(30000, 21, 115200);
        capacity.drained_virtual(state.wire.stop_us());
        state.radio_capacity = Some(capacity);
    }
    std::fs::write(&clock, "30002").unwrap();
    uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1])])
        .unwrap();
    let expected = packets[..3]
        .iter()
        .flat_map(|p| {
            let mesh = uart.recovery.as_ref().unwrap().lock().unwrap();
            build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes)
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(expected.len() <= RADIO_COMMAND_BATCH_MAX_BYTES);
    assert!(
        !uart.transmit_ready_for(255, &packets[2]),
        "UART stop bit still gates a late sibling"
    );
    std::fs::write(&clock, "30018").unwrap();
    assert!(
        !uart.transmit_ready_for(255, &packets[0]),
        "a retry must not reuse a batch slot"
    );
    assert!(
        uart.transmit_ready_for(255, &packets[2]),
        "third command arrived while the same modem packet is still open"
    );
    uart.send_data_with_priority(&packets[2], 255).unwrap();
    let mut received = vec![0; expected.len()];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(received, expected);
    assert!(
        !uart.transmit_ready_for(255, &packets[3]),
        "no fourth command may borrow capacity"
    );
    std::fs::write(&clock, "30025").unwrap();
    assert!(
        !uart.transmit_ready_for(255, &packets[3]),
        "UART completion must not renew the third slot"
    );
    let state = uart.write_lock.lock().unwrap();
    assert!(
        !state
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready(Instant::now(), Some(30025)),
        "all original per-frame airtime debt remains owed"
    );
}
#[test]
#[cfg(target_os = "linux")]
fn primary_late_single_command_joins_only_one_existing_uart_packet() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_PRIMARY_SINGLE_TAIL_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::primary_late_single_command_joins_only_one_existing_uart_packet";
    if std::env::var_os(CHILD).is_none() {
        let clock = std::env::temp_dir().join(format!(
            "gs-primary-single-tail-{}.clock",
            std::process::id()
        ));
        std::fs::write(&clock, "35000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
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
    let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND", "FLIGHT_BUZZER"].map(|name| {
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
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64000, 15, 16));
    std::fs::write(&clock, "35002").unwrap();
    uart.send_data_with_priority(&packets[0], 255).unwrap();
    assert!(
        !uart.transmit_ready_for(255, &packets[1]),
        "actual UART stop bit still applies"
    );
    std::fs::write(&clock, "35008").unwrap();
    assert!(
        uart.transmit_ready_for(255, &packets[1]),
        "late producer must use the primary's still-open packet"
    );
    uart.send_data_with_priority(&packets[1], 255).unwrap();
    let expected = packets[..2]
        .iter()
        .flat_map(|p| {
            let mesh = shared.lock().unwrap();
            build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes)
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(expected.len() <= RADIO_COMMAND_BATCH_MAX_BYTES);
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
    std::fs::write(&clock, "35014").unwrap();
    assert!(
        !uart.transmit_ready_for(255, &packets[2]),
        "the single continuation is consumed"
    );
    let error = uart.send_data_with_priority(&packets[2], 255).unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(peer.bytes_to_read().unwrap(), 0);
}
#[test]
#[cfg(target_os = "linux")]
fn relay_replayed_pair_yields_idle_boundary_and_keeps_owner_receipts_ahead() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_REPLAYED_PAIR_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::relay_replayed_pair_yields_idle_boundary_and_keeps_owner_receipts_ahead";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-replayed-pair-{}.clock", std::process::id()));
        std::fs::write(&clock, "35000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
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
    let wrap = crate::rrls::encode;
    let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND"].map(|name| {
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
    });
    let ids = packets
        .each_ref()
        .map(|p| radio_packet_boundary_contract(255, p).unwrap().0);
    let receipts = ids.map(|id| {
        serialize::pack_packet(
            &Packet::new(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                std::sync::Arc::from(id.to_le_bytes()),
            )
            .unwrap(),
        )
        .to_vec()
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    // The relay hears the AV bay; a5ab02b relays uplink only then.
    mesh.assume_av_bay_heard_for_test();
    let mut health = 1u32.to_le_bytes().to_vec();
    health.extend_from_slice(&1u32.to_le_bytes());
    health.push(0);
    mesh.incoming(true, &wrap(0, &health), 35000);
    *shared.lock().unwrap() = mesh;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64000, 35, 16));
    std::fs::write(&clock, "35088").unwrap();
    for packet in &packets {
        shared
            .lock()
            .unwrap()
            .incoming(true, &wrap(2, packet), 35088);
    }
    uart.flush_recovery_output(0).unwrap();
    let expected = packets
        .iter()
        .flat_map(|p| build_raw_uart_command_frame(&wrap(5, p)).unwrap())
        .collect::<Vec<_>>();
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
    {
        let mut state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_mut().unwrap();
        cap.committed(Instant::now(), Some(35210), 47);
        cap.committed(Instant::now(), Some(35233), 59);
        cap.committed(Instant::now(), Some(35294), 150);
        cap.drained_virtual(35307021);
    }
    std::fs::write(&clock, "35344").unwrap();
    for packet in &packets {
        shared
            .lock()
            .unwrap()
            .incoming(true, &wrap(2, packet), 35344);
    }
    uart.flush_recovery_output(0).unwrap();
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "an already-owned retry pair must not bypass the actual quiet boundary"
    );
    std::fs::write(&clock, "35363").unwrap();
    uart.flush_recovery_output(0).unwrap();
    let expected = build_raw_uart_command_frame(&wrap(5, &packets[0])).unwrap();
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "only one replay enters this physical packet"
    );
    for (i, now) in [(0, 35381), (1, 35387)] {
        std::fs::write(&clock, now.to_string()).unwrap();
        shared.lock().unwrap().incoming(false, &receipts[i], now);
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(1, &receipts[i])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual)
            .expect("return receipt must pass the retained replay");
        assert_eq!(actual, expected);
        assert_eq!(peer.bytes_to_read().unwrap(), 0);
    }
    let mut mesh = shared.lock().unwrap();
    let retained = mesh
        .begin_transmission(35387)
        .expect("second replay must remain owned");
    assert_eq!(retained.frame().bytes, wrap(5, &packets[1]));
    mesh.finish_transmission(retained, false);
}
#[test]
#[cfg(target_os = "linux")]
fn relay_air_serialized_command_sibling_keeps_one_packet_and_retained_ownership() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_RELAY_LATE_SIBLING_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::relay_air_serialized_command_sibling_keeps_one_packet_and_retained_ownership";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-relay-late-{}.clock", std::process::id()));
        std::fs::write(&clock, "35000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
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
    let wrap = crate::rrls::encode;
    let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND", "FLIGHT_BUZZER"].map(|name| {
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
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    // The relay hears the AV bay; a5ab02b relays uplink only then.
    mesh.assume_av_bay_heard_for_test();
    let mut health = 1u32.to_le_bytes().to_vec();
    health.extend_from_slice(&1u32.to_le_bytes());
    health.push(0);
    mesh.incoming(true, &wrap(0, &health), 35000);
    assert!(mesh.active(35000));
    *shared.lock().unwrap() = mesh;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64000, 15, 16));
    for (i, now) in [(0, 35089), (1, 35095)] {
        std::fs::write(&clock, now.to_string()).unwrap();
        shared
            .lock()
            .unwrap()
            .incoming(true, &wrap(2, &packets[i]), now);
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(5, &packets[i])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual)
            .expect("second air-serialized command must join the still-open relay packet");
        assert_eq!(actual, expected);
    }
    // One late sibling consumes the only remaining slot; no fresh loan,
    // priority bypass or dropped owner is allowed for the next command.
    std::fs::write(&clock, "35101").unwrap();
    shared
        .lock()
        .unwrap()
        .incoming(true, &wrap(2, &packets[2]), 35101);
    uart.flush_recovery_output(0).unwrap();
    assert_eq!(peer.bytes_to_read().unwrap(), 0);
    {
        let mut mesh = shared.lock().unwrap();
        let owned = mesh
            .begin_transmission(35101)
            .expect("refused third command remains owned");
        assert_eq!(owned.frame().bytes, wrap(5, &packets[2]));
        mesh.finish_transmission(owned, false);
    }
    std::fs::write(&clock, "35200").unwrap();
    uart.flush_recovery_output(0).unwrap();
    let expected = build_raw_uart_command_frame(&wrap(5, &packets[2])).unwrap();
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
    assert!(shared.lock().unwrap().begin_transmission(35200).is_none());
}
#[test]
#[cfg(target_os = "linux")]
fn relay_air_serialized_receipt_sibling_keeps_one_packet_and_retained_ownership() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_RELAY_LATE_RECEIPT_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::relay_air_serialized_receipt_sibling_keeps_one_packet_and_retained_ownership";
    if std::env::var_os(CHILD).is_none() {
        let clock = std::env::temp_dir().join(format!(
            "gs-relay-late-receipt-{}.clock",
            std::process::id()
        ));
        std::fs::write(&clock, "35000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &clock)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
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
    let wrap = crate::rrls::encode;
    let packets = [101u64, 102, 103].map(|id| {
        serialize::pack_packet(
            &Packet::new(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                id,
                std::sync::Arc::from(id.to_le_bytes()),
            )
            .unwrap(),
        )
        .to_vec()
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    // The relay hears the AV bay; a5ab02b relays uplink only then.
    mesh.assume_av_bay_heard_for_test();
    let mut health = 1u32.to_le_bytes().to_vec();
    health.extend_from_slice(&1u32.to_le_bytes());
    health.push(0);
    mesh.incoming(true, &wrap(0, &health), 35000);
    assert!(mesh.active(35000));
    *shared.lock().unwrap() = mesh;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64000, 15, 16));
    for (i, now) in [(0, 35089), (1, 35095)] {
        std::fs::write(&clock, now.to_string()).unwrap();
        shared.lock().unwrap().incoming(false, &packets[i], now);
        uart.flush_recovery_output(0).unwrap();
        let expected = build_raw_uart_command_frame(&wrap(1, &packets[i])).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual)
            .expect("second air-serialized receipt must join the still-open relay packet");
        assert_eq!(actual, expected);
    }
    // One late sibling consumes the only remaining slot; no fresh loan,
    // priority bypass or dropped owner is allowed for the next receipt.
    std::fs::write(&clock, "35101").unwrap();
    shared.lock().unwrap().incoming(false, &packets[2], 35101);
    uart.flush_recovery_output(0).unwrap();
    assert_eq!(peer.bytes_to_read().unwrap(), 0);
    {
        let mut mesh = shared.lock().unwrap();
        let owned = mesh
            .begin_transmission(35101)
            .expect("refused third receipt remains owned");
        assert_eq!(owned.frame().bytes, wrap(1, &packets[2]));
        mesh.finish_transmission(owned, false);
    }
    std::fs::write(&clock, "35200").unwrap();
    uart.flush_recovery_output(0).unwrap();
    let expected = build_raw_uart_command_frame(&wrap(1, &packets[2])).unwrap();
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
    assert!(shared.lock().unwrap().begin_transmission(35200).is_none());
}
#[test]
#[cfg(target_os = "linux")]
fn three_managed_commands_share_the_existing_radio_frame_bound() {
    crate::telemetry_schema::initialize().unwrap();
    let packets = ["FLIGHT_STATE", "AV_BAY_UNDERGLOW", "FLIGHT_BUZZER"].map(|name| {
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
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    let expected = packets
        .iter()
        .flat_map(|p| {
            let shared = uart.recovery.as_ref().unwrap().lock().unwrap();
            build_raw_uart_command_frame(&shared.local_tx(false, p, shared.now()).unwrap().bytes)
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(expected.len() <= 192);
    assert!(packets.iter().all(|p| is_radio_batch_command(255, p)));
    let mut corrupt = packets[2].clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(
        uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1]), (255, &corrupt)])
            .is_err()
    );
    assert_eq!(peer.bytes_to_read().unwrap(), 0);
    uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1]), (255, &packets[2])])
        .unwrap();
    let mut received = vec![0; expected.len()];
    std::io::Read::read_exact(&mut peer, &mut received).unwrap();
    assert_eq!(received, expected);
}
#[test]
#[cfg(target_os = "linux")]
fn command_pair_uart_keeps_original_frames_and_blocks_additional_loan() {
    crate::telemetry_schema::initialize().unwrap();
    let packets = ["AV_BAY_UNDERGLOW", "FLIGHT_COMMAND"].map(|name| {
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
    });
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64_000, 15, 16));
    let expected = packets
        .iter()
        .flat_map(|p| {
            let shared = uart.recovery.as_ref().unwrap().lock().unwrap();
            build_raw_uart_command_frame(&shared.local_tx(false, p, shared.now()).unwrap().bytes)
                .unwrap()
        })
        .collect::<Vec<_>>();
    let packet = serialize::unpack_packet(&packets[1]).unwrap();
    for header in [
        serialize::ReliableHeader {
            flags: 0,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNORDERED,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_ACK_ONLY,
            seq: 0,
            ack: 7,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
            seq: 7,
            ack: 0,
        },
        serialize::ReliableHeader {
            flags: serialize::RELIABLE_FLAG_UNSEQUENCED,
            seq: 0,
            ack: 11,
        },
    ] {
        let ineligible = serialize::pack_packet_with_reliable(&packet, header);
        assert!(!is_radio_batch_command(255, &ineligible));
        assert!(
            uart.send_command_batch(&[(255, &packets[0]), (255, &ineligible)])
                .is_err()
        );
    }
    let mut malformed = packets[1].clone();
    let removed = malformed.len() - 5;
    malformed.remove(removed);
    let end = malformed.len() - 4;
    let crc = crc32fast::hash(&malformed[..end]);
    malformed[end..].copy_from_slice(&crc.to_le_bytes());
    assert!(serialize::peek_frame_info(&malformed).is_ok());
    assert!(serialize::unpack_packet(&malformed).is_err());
    assert!(!is_radio_batch_command(255, &malformed));
    assert!(
        uart.send_command_batch(&[(255, &packets[0]), (255, &malformed)])
            .is_err()
    );
    assert!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready(Instant::now(), None),
        "invalid payload never spends capacity or a logical boundary"
    );
    let mut probe = [0; 1];
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    assert!(
        peer.read(&mut probe).is_err(),
        "malformed second frame must be rejected before either write"
    );
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let len = expected.len();
    assert!(len <= 128);
    let reader = std::thread::spawn(move || {
        let mut actual = vec![0; len];
        peer.read_exact(&mut actual).unwrap();
        (peer, actual)
    });
    uart.send_command_batch(&[(255, &packets[0]), (255, &packets[1])])
        .unwrap();
    let (_peer, actual) = reader.join().unwrap();
    assert_eq!(actual, expected);
    assert!(
        !uart.transmit_ready_for(255, &packets[0]),
        "combined close retains actual UART quiet"
    );
}
#[cfg(target_os = "linux")]
pub(super) fn mesh_receipt_pair_fixture(
    port: serialport::TTYPort,
) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
    crate::telemetry_schema::initialize().unwrap();
    let (uart, shared, _) = recovery_uart_fixture(port);
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    let mut health = 1u32.to_le_bytes().to_vec();
    health.extend_from_slice(&1u32.to_le_bytes());
    health.push(0);
    let health = crate::rrls::encode(0, &health);
    mesh.incoming(true, &health, 0);
    for id in [10u64, 11] {
        let bytes = serialize::pack_packet(
            &Packet::new(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "RF",
                1,
                std::sync::Arc::from(id.to_le_bytes()),
            )
            .unwrap(),
        );
        mesh.incoming(false, &bytes, 0);
    }
    let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
    assert!(tx.follower_frame().is_some());
    let mut expected = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
    expected.extend_from_slice(
        &build_raw_uart_command_frame(&tx.follower_frame().unwrap().bytes).unwrap(),
    );
    mesh.finish_bounded_transmission(tx, false);
    *shared.lock().unwrap() = mesh;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64_000, 35, 16));
    (uart, shared, expected)
}
#[test]
#[cfg(target_os = "linux")]
fn mesh_receipt_pair_uart_writes_both_original_frames_in_one_owned_admission() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, expected) = mesh_receipt_pair_fixture(port);
    let len = expected.len();
    assert!(len <= 128);
    let reader = std::thread::spawn(move || {
        let mut actual = vec![0; len];
        peer.read_exact(&mut actual).unwrap();
        (peer, actual)
    });
    uart.flush_recovery_output(0).unwrap();
    let (_peer, actual) = reader.join().unwrap();
    assert_eq!(actual, expected);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
    assert!(
        !uart
            .write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready(Instant::now(), None)
    );
}
#[test]
#[cfg(target_os = "linux")]
fn mesh_receipt_pair_uart_failure_restores_both_original_frames() {
    const CHILD: &str = "GS_MESH_RECEIPT_FAILURE_CHILD";
    const NAME: &str = "comms::raw_uart_tests::command_batching::mesh_receipt_pair_uart_failure_restores_both_original_frames";
    if std::env::var_os(CHILD).is_none() {
        // TTYPort::pair's master lacks CLOEXEC. A concurrently spawned air
        // campaign can inherit it and keep this slave writable after drop.
        // Create this test's PTY only after entering its isolated process.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env_remove("GS_SIMULATED_SERIAL_PTY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated closed-PTY ownership regression failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    let (peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, shared, expected) = mesh_receipt_pair_fixture(port);
    drop(peer);
    assert!(uart.flush_recovery_output(0).is_err());
    assert_eq!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ordinary_service_credit_ms(),
        0
    );
    let mut mesh = shared.lock().unwrap();
    let tx = mesh.begin_bounded_transmission(0, 0, false, 2).unwrap();
    let mut actual = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
    actual.extend_from_slice(
        &build_raw_uart_command_frame(&tx.follower_frame().unwrap().bytes).unwrap(),
    );
    assert_eq!(actual, expected);
    mesh.finish_bounded_transmission(tx, false);
    assert!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready(Instant::now(), None)
    );
}
