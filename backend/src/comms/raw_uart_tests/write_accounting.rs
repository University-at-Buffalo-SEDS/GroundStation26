//! Counted UART writes, failure retention and short writes.

use super::*;

#[test]
#[cfg(target_os = "linux")]
fn counted_uart_error_reports_the_physical_prefix_without_completing_logical_packets() {
    let (sender, _peer) = UnixStream::pair().unwrap();
    sender.set_nonblocking(true).unwrap();
    let mut accepted = 0;
    let bytes = vec![0u8; 2_000_000];
    assert!(
        write_all_fd_with_poll_counted(
            sender.as_raw_fd(),
            &bytes,
            Duration::from_millis(1),
            &mut accepted
        )
        .is_err()
    );
    assert!(accepted > 0 && accepted < bytes.len());
    // Caller still owns every original byte after a failed physical write.
    assert_eq!(bytes.len(), 2_000_000);
    let wall = Instant::now();
    let mut capacity = rfd_capacity::Capacity::new(64_000, 15, 16);
    capacity.committed(wall, Some(10), accepted);
    assert_eq!(
        capacity.ordinary_service_credit_ms(),
        0,
        "partial logical IO cannot fund a close"
    );
    assert!(
        !capacity.ready(wall, Some(11)),
        "accepted partial bytes retain full airtime debt"
    );
}
#[test]
#[cfg(unix)]
fn recovery_uart_failed_write_retains_the_exact_queued_frame() {
    let (peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, shared, expected) = recovery_uart_fixture(port);
    drop(peer);
    assert!(
        uart.drain_recovery_frames().is_err(),
        "closed PTY must fail IO"
    );
    let mut mesh = shared.lock().unwrap();
    let transmission = mesh.begin_transmission(0).expect("failed frame retained");
    assert_eq!(
        build_raw_uart_command_frame(&transmission.frame().bytes).unwrap(),
        expected
    );
    mesh.finish_transmission(transmission, false);
}
#[test]
#[cfg(unix)]
fn recovery_uart_success_releases_only_the_written_frame() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, expected) = recovery_uart_fixture(port);
    // A PTY driver may wait for its peer during flush; real UART TX/RX
    // proceed concurrently too. Start the reader before draining output.
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut actual = vec![0; length];
        peer.read_exact(&mut actual).unwrap();
        (peer, actual)
    });
    uart.drain_recovery_frames().unwrap();
    let (_peer, actual) = reader.join().unwrap();
    assert_eq!(actual, expected);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
}
#[test]
#[cfg(unix)]
fn completed_mesh_ordinary_uart_io_funds_only_the_written_frame() {
    crate::telemetry_schema::initialize().unwrap();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Rrls, 2);
    let mut health = 1u32.to_le_bytes().to_vec();
    health.extend_from_slice(&1u32.to_le_bytes());
    health.push(0);
    let health = crate::rrls::encode(0, &health);
    mesh.incoming(true, &health, 0);
    let bytes = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("BAROMETER_DATA"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "FC",
            1,
            std::sync::Arc::from([0u8; 12]),
        )
        .unwrap(),
    );
    mesh.incoming(false, &bytes, 0);
    let tx = mesh.begin_transmission(0).unwrap();
    let expected = if tx.frame().command {
        build_raw_uart_command_frame(&tx.frame().bytes).unwrap()
    } else {
        build_raw_uart_frame(&tx.frame().bytes).unwrap()
    };
    assert!(tx.successful_ordinary_service_bytes() > 0);
    mesh.finish_transmission(tx, false);
    *shared.lock().unwrap() = mesh;
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(64_000, 35, 16));
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut actual = vec![0; length];
        peer.read_exact(&mut actual).unwrap();
        (peer, actual)
    });
    uart.flush_recovery_output(0).unwrap();
    let (_peer, actual) = reader.join().unwrap();
    assert_eq!(actual, expected);
    let state = uart.write_lock.lock().unwrap();
    let cap = state.radio_capacity.as_ref().unwrap();
    let earned = ((length + 16) * 8000).div_ceil(22_400).min(55) as u8;
    assert_eq!(cap.ordinary_service_credit_ms(), earned);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
}
#[test]
#[cfg(target_os = "linux")]
fn scalar_uart_short_write_must_retain_physical_prefix_debt() {
    struct ResetBudget;
    impl Drop for ResetBudget {
        fn drop(&mut self) {
            SCALAR_UART_WRITE_BUDGET.with(|slot| slot.set(None));
        }
    }
    for accepted_limit in [512usize, 1024, 2048, 3072] {
        let (mut peer, port) = serialport::TTYPort::pair().unwrap();
        configure_linux_raw_serial(port.as_raw_fd(), 115200, false).unwrap();
        peer.set_timeout(Duration::from_secs(1)).unwrap();
        let (mut uart, _, _) = recovery_uart_fixture(port);
        uart.recovery = None;
        uart.write_lock.lock().unwrap().radio_capacity =
            Some(rfd_capacity::Capacity::new(64_000, 35, 16));
        SCALAR_UART_WRITE_BUDGET.with(|slot| {
            assert!(
                slot.replace(Some((uart.inner.as_raw_fd(), accepted_limit)))
                    .is_none()
            )
        });
        let _reset = ResetBudget;
        let payload = vec![0x77u8; 4096];
        let result = uart.send_data_with_priority(&payload, 0);
        assert!(
            result.is_err(),
            "the complete logical frame must remain retryable"
        );
        let mut physical_prefix = vec![0; accepted_limit];
        peer.read_exact(&mut physical_prefix).unwrap();
        assert_eq!(
            physical_prefix,
            build_raw_uart_frame(&payload).unwrap()[..accepted_limit]
        );
        assert!(accepted_limit > 0 && accepted_limit < payload.len() + RAW_UART_FRAME_HEADER_SIZE);
        let state = uart.write_lock.lock().unwrap();
        let cap = state.radio_capacity.as_ref().unwrap();
        let debt_ms = ((accepted_limit + 16) * 8000).div_ceil(22_400);
        assert!(
            !cap.ready(Instant::now(), None),
            "actual physical prefix stays charged after logical failure"
        );
        assert_eq!(cap.ordinary_service_credit_ms(), 0);
        if let Some(clock) = crate::simulation_clock_ms() {
            let stop = clock * 1000 + (accepted_limit as u64 * 10_000_000).div_ceil(115_200);
            assert_eq!(state.wire.stop_us(), stop);
            assert_eq!(cap.next_packet_virtual_ms(), Some(stop.div_ceil(1000) + 55));
            assert!(!cap.ready(Instant::now(), Some(clock + debt_ms as u64 - 1)));
            assert!(cap.ready(Instant::now(), Some(clock + debt_ms as u64)));
        }
    }
}
#[test]
#[cfg(target_os = "linux")]
fn virtual_scalar_uart_partial_preserves_accepted_stop_and_quiet() {
    crate::mode_suite!(Hitl);
    let path =
        std::env::temp_dir().join(format!("gs-scalar-prefix-clock-{}.txt", std::process::id()));
    std::fs::write(&path, "9080").unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "comms::raw_uart_tests::write_accounting::scalar_uart_short_write_must_retain_physical_prefix_debt",
            "--nocapture",
            "--test-threads=1",
        ])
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
}
#[test]
fn i2c_adapter_passes_small_transport_fragments_to_router_reassembly() {
    let delivered = Arc::new(Mutex::new(Vec::<Packet>::new()));
    let delivered_from_handler = delivered.clone();
    let receiver = Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                delivered_from_handler.lock().unwrap().push(packet.clone());
                Ok(())
            },
        ),
    ]));
    let receiver_side = receiver.add_side_packed_small_packets("pico-i2c", |_| Ok(()), 24);
    let fragments = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let fragments_from_tx = fragments.clone();
    let sender = Router::new(sedsnet::router::RouterConfig::new([]));
    sender.add_side_packed_small_packets(
        "gateway-uart",
        move |payload| {
            fragments_from_tx.lock().unwrap().push(payload.to_vec());
            Ok(())
        },
        24,
    );
    let packet = Packet::from_f32_slice(
        crate::telemetry_schema::data_type("GPS_DATA"),
        &[1.0, 2.0, 3.0],
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        123,
    )
    .unwrap();
    sender.tx(packet.clone()).unwrap();

    let fragments = fragments.lock().unwrap().clone();
    assert!(fragments.len() > 1, "test packet was not fragmented");
    for fragment in fragments {
        let framed = build_raw_uart_frame(&fragment).unwrap();
        assert!(queue_i2c_router_payload(&receiver, receiver_side, &framed, &mut |_| {},).unwrap());
    }
    receiver.process_all_queues().unwrap();

    let delivered = delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].data_type(), packet.data_type());
    assert_eq!(delivered[0].payload(), packet.payload());
}
