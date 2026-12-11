//! Receipt promotion, packet boundaries and critical UART writes.

use super::*;

#[test]
fn receipt_promotion_requires_a_valid_canonical_ack_despite_priority_cap() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = sedsnet::packet::Packet::new(
        sedsnet::config::DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        "RF",
        1,
        42u64.to_le_bytes().to_vec().into(),
    )
    .unwrap();
    let bytes = serialize::pack_packet(&packet);
    assert!(is_radio_packet_receipt(254, &bytes));
    assert!(is_radio_packet_receipt(255, &bytes));
    assert!(!is_radio_packet_receipt(0, &bytes));
    let mut corrupt = bytes.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(!is_radio_packet_receipt(255, &corrupt));
    // A CRC-valid ACK whose payload is one byte short of a packet ID.
    let mut malformed = bytes.to_vec();
    malformed.truncate(malformed.len() - 4);
    malformed.pop();
    malformed.extend_from_slice(&crc32fast::hash(&malformed).to_le_bytes());
    assert!(!is_radio_packet_receipt(255, &malformed));
    assert!(!is_radio_packet_receipt(255, b"\x61\x01\x08 fake ack"));
    assert!(!is_radio_packet_receipt(
        255,
        &crate::rrls::encode(6, b" fake ack")
    ));
    let hop_ack = serialize::pack_reliable_ack(
        "RF",
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        1,
        1,
    );
    assert!(
        !is_radio_packet_receipt(255, &hop_ack),
        "the separate allowance is only for canonical ReliableAck receipts"
    );
}
#[test]
#[cfg(target_os = "linux")]
fn virtual_uart_direct_and_mesh_close_wait_for_accumulated_stop() {
    crate::mode_suite!(Hitl);
    const CHILD: &str = "GS_ACCUMULATED_UART_CHILD";
    const NAME: &str = "comms::raw_uart_tests::receipt_promotion::virtual_uart_direct_and_mesh_close_wait_for_accumulated_stop";
    if std::env::var_os(CHILD).is_none() {
        let path = std::env::temp_dir().join(format!("gs-wire-clock-{}.txt", std::process::id()));
        std::fs::write(&path, "9080").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &path)
            .env("GS_SIMULATED_SERIAL_PTY", "1")
            .output()
            .unwrap();
        let _ = std::fs::remove_file(path);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        sedsnet::config::DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        "RF",
        1,
        42u64.to_le_bytes().to_vec().into(),
    )
    .unwrap();
    let bytes = serialize::pack_packet(&packet);
    for mesh_path in [false, true] {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        let expected = if mesh_path {
            let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 1);
            let mut health = 1u32.to_le_bytes().to_vec();
            health.extend_from_slice(&0u32.to_le_bytes());
            health.push(0);
            let health = crate::rrls::encode(0, &health);
            mesh.incoming(true, &health, 9080);
            mesh.incoming(false, &bytes, 9080);
            let tx = mesh.begin_transmission(9080).unwrap();
            let expected = build_raw_uart_command_frame(&tx.frame().bytes).unwrap();
            mesh.finish_transmission(tx, false);
            uart.recovery = Some(Arc::new(Mutex::new(mesh)));
            expected
        } else {
            build_raw_uart_frame(&bytes).unwrap()
        };
        let length = expected.len();
        let reader = std::thread::spawn(move || {
            let mut out = vec![0; length];
            peer.read_exact(&mut out).unwrap();
            (out, peer)
        });
        {
            let mut state = uart.write_lock.lock().unwrap();
            let mut cap = rfd_capacity::Capacity::new(64_000, 35, 16);
            state.wire.committed(9080, 75, 115_200);
            cap.committed(Instant::now(), Some(9080), 75);
            cap.drained_virtual(state.wire.stop_us());
            state.radio_capacity = Some(cap);
        }
        if mesh_path {
            uart.flush_recovery_output(0).unwrap();
        } else {
            uart.send_data_with_priority(&bytes, 254).unwrap();
        }
        let state = uart.write_lock.lock().unwrap();
        let until = state.wire.stop_us().div_ceil(1000) + 55;
        let cap = state.radio_capacity.as_ref().unwrap();
        assert!(
            !cap.ready(Instant::now(), Some(until - 1)),
            "path={mesh_path}"
        );
        assert!(cap.ready(Instant::now(), Some(until)), "path={mesh_path}");
        assert_eq!(reader.join().unwrap().0, expected);
    }
}
#[test]
#[cfg(unix)]
fn uart_receipt_promotion_survives_the_trusted_mesh_priority_cap() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = sedsnet::packet::Packet::new(
        sedsnet::config::DataType::ReliableAck,
        &[sedsnet::config::DataEndpoint::TelemetryError],
        "RF",
        1,
        42u64.to_le_bytes().to_vec().into(),
    )
    .unwrap();
    let bytes = serialize::pack_packet(&packet);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(1)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    uart.recovery = None;
    let length = bytes.len() + 4;
    let reader = std::thread::spawn(move || {
        let mut out = vec![0; length];
        peer.read_exact(&mut out).unwrap();
        (peer, out)
    });
    let mut cap = rfd_capacity::Capacity::new(64_000, 35, 16);
    cap.close_packet_batch(Instant::now(), None);
    uart.write_lock.lock().unwrap().radio_capacity = Some(cap);
    uart.send_data_with_priority(&bytes, 254).unwrap();
    let completed = Instant::now();
    let state = uart.write_lock.lock().unwrap();
    let cap = state.radio_capacity.as_ref().unwrap();
    assert!(!cap.ready(completed + Duration::from_millis(40), None));
    assert!(cap.ready(completed + Duration::from_millis(80), None));
    let (_peer, actual) = reader.join().unwrap();
    assert_eq!(actual, build_raw_uart_frame(&bytes).unwrap());
}
#[test]
fn packet_boundary_uses_trusted_command_priority_and_actual_schema_reliability() {
    crate::telemetry_schema::initialize().unwrap();
    let wire = |name: &str, size: usize| {
        let packet = Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            1,
            vec![0; size].into(),
        )
        .unwrap();
        sedsnet::wire_format::pack_packet(&packet)
    };
    for (name, size) in [
        ("FLIGHT_COMMAND", 1),
        ("FLIGHT_STATE", 1),
        ("AV_BAY_UNDERGLOW", 1),
        ("FLIGHT_BUZZER", 1),
    ] {
        let packet = wire(name, size);
        assert!(
            closes_radio_packet_batch(255, &packet),
            "{name} unsequenced canonical commands retain schema delivery intent"
        );
        assert!(
            !closes_radio_packet_batch(0, &packet),
            "untrusted/default priority must not close {name}"
        );
    }
    for (name, size) in [("HEARTBEAT", 0), ("GPS_DATA", 12), ("IMU_DATA", 24)] {
        assert!(
            !closes_radio_packet_batch(255, &wire(name, size)),
            "routine {name} must keep batching"
        );
    }
    let ack = sedsnet::wire_format::pack_reliable_ack(
        "RF",
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        1,
        1,
    );
    assert!(closes_radio_packet_batch(255, &ack));
    assert!(!closes_radio_packet_batch(255, b"\x61 opaque bootstrap"));
    assert!(!closes_radio_packet_batch(
        255,
        &crate::rrls::encode(0, b" health")
    ));
}
#[test]
#[cfg(unix)]
fn successful_critical_uart_write_flushes_without_changing_ordinary_batching() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        1,
        vec![0; 1].into(),
    )
    .unwrap();
    let bytes = sedsnet::wire_format::pack_packet(&packet);
    for priority in [0, 200] {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 35, 16));
        let length = bytes.len() + 4;
        let reader = std::thread::spawn(move || {
            let mut out = vec![0; length];
            peer.read_exact(&mut out).unwrap();
            (out, peer)
        });
        uart.send_data_with_priority(&bytes, priority).unwrap();
        let completed = Instant::now();
        let state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        assert_eq!(
            cap.ready(completed + Duration::from_millis(40), None),
            priority == 0
        );
        assert!(cap.ready(completed + Duration::from_millis(80), None));
        assert_eq!(
            cap.ordinary_service_credit_ms() > 0,
            priority == 0,
            "only completed ordinary IO funds another close, including on wall-clock UART"
        );
        assert_eq!(
            reader.join().unwrap().0,
            build_raw_uart_frame(&bytes).unwrap()
        );
    }
}
#[test]
#[cfg(unix)]
fn critical_uart_borrows_bulk_debt_once_and_preserves_exact_wire_bytes() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        1,
        vec![0; 1].into(),
    )
    .unwrap();
    let bytes = sedsnet::wire_format::pack_packet(&packet);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(1)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    uart.recovery = None;
    let base = Instant::now() - Duration::from_millis(35);
    let mut capacity = rfd_capacity::Capacity::new(64_000, 15, 16);
    capacity.committed(base, None, 204);
    uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    assert!(!uart.transmit_ready());
    assert!(uart.transmit_ready_for(200, &bytes));
    assert!(
        uart.transmit_ready_for(200, &bytes),
        "readiness alone cannot consume the one loan"
    );
    let expected = build_raw_uart_frame(&bytes).unwrap();
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut out = vec![0; length];
        peer.read_exact(&mut out).unwrap();
        (out, peer)
    });
    uart.send_data_with_priority(&bytes, 200).unwrap();
    assert!(
        !uart.transmit_ready_for(200, &bytes),
        "another critical frame cannot borrow before debt repayment"
    );
    let state = uart.write_lock.lock().unwrap();
    let cap = state.radio_capacity.as_ref().unwrap();
    let cost = ((length + 16) * 8000).div_ceil(9600) as u64;
    assert!(!cap.ready(base + Duration::from_millis(183 + cost), None));
    assert!(cap.ready(base + Duration::from_millis(184 + cost), None));
    assert_eq!(reader.join().unwrap().0, expected);
}
#[test]
#[cfg(unix)]
fn rejected_critical_uart_write_cannot_close_or_charge_a_batch() {
    crate::telemetry_schema::initialize().unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        1,
        vec![0; 1].into(),
    )
    .unwrap();
    let bytes = sedsnet::wire_format::pack_packet(&packet);
    let (peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    uart.recovery = None;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64_000, 35, 16));
    drop(peer);
    assert!(uart.send_data_with_priority(&bytes, 200).is_err());
    assert!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready(Instant::now(), None),
        "failed IO must not create airtime or a packet boundary reservation"
    );
}
#[test]
#[cfg(target_os = "linux")]
fn hardware_flow_control_preserves_termios_and_fails_closed_without_cts_status() {
    let (peer, port) = serialport::TTYPort::pair().unwrap();
    for hardware in [true, false] {
        configure_linux_raw_serial(port.as_raw_fd(), 115200, hardware).unwrap();
        let mut tty: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(port.as_raw_fd(), &mut tty) }, 0);
        assert_eq!(tty.c_cflag & libc::CRTSCTS != 0, hardware);
        assert_eq!(tty.c_cflag & libc::CSIZE, libc::CS8);
        assert_eq!(tty.c_iflag, 0, "raw bytes must not be translated");
    }
    let (mut uart, _, _) = recovery_uart_fixture(port);
    uart.recovery = None;
    assert!(uart.poll_hardware_flow_control().unwrap());
    uart.hardware_flow_control = true;
    assert!(!uart.transmit_ready());
    let clone = uart.try_clone_tx().unwrap().unwrap();
    assert!(
        !clone.transmit_ready(),
        "clone must share the CTS admission gate"
    );
    uart.write_lock.lock().unwrap().cts_ready = true;
    assert!(uart.transmit_ready());
    // Linux PTYs have no modem-status pins. A failed status query must
    // clear stale readiness and leave every output byte unsubmitted.
    assert!(uart.poll_hardware_flow_control().is_err());
    assert!(!uart.transmit_ready());
    assert!(uart.send_data_with_priority(b"not submitted", 200).is_err());
    assert_eq!(peer.bytes_to_read().unwrap(), 0);
}
