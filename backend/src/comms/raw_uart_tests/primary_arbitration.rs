//! Primary RX/TX arbitration and the shared physical quota.

use super::*;

#[cfg(unix)]
pub(in crate::comms) fn recovery_uart_fixture(
    port: serialport::TTYPort,
) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
    let mut mesh = crate::rrls::Mesh::new(crate::rrls::Role::Primary, 1);
    mesh.tick(0);
    let transmission = mesh.begin_transmission(0).expect("initial health frame");
    let frame = transmission.frame();
    assert!(frame.command);
    let expected = build_raw_uart_command_frame(&frame.bytes).unwrap();
    mesh.finish_transmission(transmission, false);
    let shared = Arc::new(Mutex::new(mesh));
    let uart = UartComms {
        #[cfg(target_os = "linux")]
        inner: port,
        #[cfg(not(target_os = "linux"))]
        inner: Box::new(port),
        side_id: None,
        rx_buf: Vec::new(),
        raw_uart_frame_wait: RawUartFrameWait::default(),
        raw_uart_data_frames: VecDeque::new(),
        raw_uart_data_trailing: VecDeque::new(),
        last_take_trailing: 0,
        radio_window_updates: VecDeque::new(),
        protocol: SerialProtocol::RawUart,
        recovery: Some(shared.clone()),
        write_lock: Default::default(),
        heard_air: Default::default(),
        baud_rate: 115200,
        hardware_flow_control: false,
        slow_start_deadline: None,
        last_rx_read: None,
    };
    (uart, shared, expected)
}
#[cfg(target_os = "linux")]
pub(super) fn primary_ordinary_arbitration_fixture(
    port: serialport::TTYPort,
) -> (UartComms, crate::rrls::Shared, Vec<u8>) {
    let (uart, shared, _) = recovery_uart_fixture(port);
    let expected = {
        let mut mesh = shared.lock().unwrap();
        let health = mesh.begin_transmission(0).unwrap();
        mesh.finish_transmission(health, true);
        let mut ready = 1u32.to_le_bytes().to_vec();
        ready.extend(0u32.to_le_bytes());
        mesh.incoming(true, &crate::rrls::encode(7, &ready), 0);
        assert!(mesh.queue_settings(b"TC04 opaque original owner", 0));
        let owner = mesh.begin_transmission(0).unwrap();
        let wire = build_raw_uart_command_frame(&owner.frame().bytes).unwrap();
        mesh.finish_transmission(owner, false);
        wire
    };
    (uart, shared, expected)
}
#[test]
#[cfg(target_os = "linux")]
fn primary_rx_cannot_start_zero_written_or_restored_ordinary_owner() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(100)).unwrap();
    let (mut rx, shared, expected) = primary_ordinary_arbitration_fixture(port);
    let mut tx = rx.try_clone_tx().unwrap().unwrap();
    let owner = shared.lock().unwrap().begin_transmission(0).unwrap();
    rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO)
        .unwrap();
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "RX cannot resume another clone's zero-written reservation"
    );
    shared.lock().unwrap().finish_transmission(owner, false);
    rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO)
        .unwrap();
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "restored ordinary owner still requires TX arbitration"
    );
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut bytes = vec![0; length];
        peer.read_exact(&mut bytes).unwrap();
        // Keep the stable PTY peer alive through the writer's final
        // drain/ioctl; closing it immediately after read races EIO.
        (bytes, peer)
    });
    tx.service_background_transmit().unwrap();
    assert_eq!(reader.join().unwrap().0, expected);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
}
#[test]
#[cfg(target_os = "linux")]
fn primary_rx_cannot_interleave_with_partial_ordinary_error_and_retains_exact_owner() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(2)).unwrap();
    let (mut rx, shared, expected) = primary_ordinary_arbitration_fixture(port);
    let mut tx = rx.try_clone_tx().unwrap().unwrap();
    let write_started = Instant::now();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::sync_channel(1);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
    let writer = std::thread::spawn(move || {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SCALAR_UART_WRITE_BUDGET.with(|v| v.set(None));
            }
        }
        // -1 scopes the syscall limit to this test thread's single actual
        // cloned CommsDevice, whose private fd is intentionally erased.
        SCALAR_UART_WRITE_BUDGET.with(|v| v.set(Some((-1, 7))));
        SCALAR_UART_AFTER_WRITE_PAUSE.with(|v| *v.borrow_mut() = Some((accepted_tx, resume_rx)));
        let _reset = Reset;
        tx.service_background_transmit()
    });
    assert_eq!(accepted_rx.recv_timeout(Duration::from_secs(1)).unwrap(), 7);
    let mut prefix = [0; 7];
    peer.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, &expected[..7]);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        entered_tx.send(()).unwrap();
        let result = rx.recv_serialized_packets_with_timeout(&mut |_| {}, Duration::ZERO);
        done_tx.send(result.is_ok()).unwrap();
        rx
    });
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(
        matches!(
            done_rx.recv_timeout(Duration::from_millis(25)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "RX cannot insert another frame into an active counted write"
    );
    resume_tx.send(()).unwrap();
    assert!(
        writer.join().unwrap().is_err(),
        "terminal partial write is not logical completion"
    );
    assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
    let rx = reader.join().unwrap();
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "RX does not restart the restored ordinary owner after the failed prefix"
    );
    let mut mesh = shared.lock().unwrap();
    let owner = mesh
        .begin_transmission(0)
        .expect("whole exact owner retained for conservative retry");
    assert_eq!(
        build_raw_uart_command_frame(&owner.frame().bytes).unwrap(),
        expected
    );
    mesh.finish_transmission(owner, false);
    drop(mesh);
    let state = rx.write_lock.lock().unwrap();
    let cap = state.radio_capacity.as_ref().unwrap();
    assert!(
        !cap.ready(write_started, crate::simulation_clock_ms()),
        "physical prefix charges its original reservation; elapsed timeout is not a debt refund"
    );
    assert_eq!(
        cap.ordinary_service_credit_ms(),
        0,
        "partial owner earns no completion credit"
    );
}
#[test]
#[cfg(target_os = "linux")]
fn primary_common_background_selection_sends_one_owner_and_preserves_mode_progress() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(1)).unwrap();
    let (uart, shared, _) = recovery_uart_fixture(port);
    let (expected, expected_mode) = {
        let mut mesh = shared.lock().unwrap();
        let health = mesh.begin_transmission(0).unwrap();
        mesh.finish_transmission(health, true);
        assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 0));
        let mode = mesh.begin_mode_reply_transmission(0).unwrap();
        let expected_mode = build_raw_uart_command_frame(&mode.frame().bytes).unwrap();
        mesh.finish_transmission(mode, false);
        let mut cp = vec![0; 132];
        cp[..4].copy_from_slice(b"CP\x01\x00");
        assert!(
            mesh.queue_command_proxy(&cp, 0),
            "structurally admitted host metadata only; no authenticated execution"
        );
        assert!(
            mesh.begin_mode_reply_transmission(0).is_none(),
            "existing protected host-control precedence is preserved"
        );
        let owner = mesh.begin_transmission(0).unwrap();
        assert_eq!(crate::rrls::kind_of(&owner.frame().bytes), Some(11));
        let expected = build_raw_uart_command_frame(&owner.frame().bytes).unwrap();
        mesh.finish_transmission(owner, false);
        (expected, expected_mode)
    };
    let mut tx = uart.try_clone_tx().unwrap().unwrap();
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut bytes = vec![0; length];
        peer.read_exact(&mut bytes).unwrap();
        (peer, bytes)
    });
    tx.service_background_transmit().unwrap();
    let (mut peer, bytes) = reader.join().unwrap();
    assert_eq!(bytes, expected);
    assert_eq!(
        peer.bytes_to_read().unwrap(),
        0,
        "one common SDK decision authorizes exactly one Mesh owner"
    );
    {
        let mut mesh = shared.lock().unwrap();
        let retained = mesh
            .begin_mode_reply_transmission(0)
            .expect("finite protected cohort retains the exact mode for a later funded turn");
        assert_eq!(
            build_raw_uart_command_frame(&retained.frame().bytes).unwrap(),
            expected_mode
        );
        mesh.finish_transmission(retained, false);
    }
    let length = expected_mode.len();
    let reader = std::thread::spawn(move || {
        let mut bytes = vec![0; length];
        peer.read_exact(&mut bytes).unwrap();
        // Keep the stable PTY peer alive through the writer's final
        // drain/ioctl; closing it immediately after read races EIO.
        (bytes, peer)
    });
    let deadline = Instant::now() + Duration::from_secs(1);
    while !tx.transmit_ready() {
        assert!(
            Instant::now() < deadline,
            "existing quota must repay without a larger loan"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    tx.service_background_transmit().unwrap();
    assert_eq!(reader.join().unwrap().0, expected_mode);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
}
#[test]
#[cfg(target_os = "linux")]
fn background_mode_reply_uses_existing_shared_quota_without_early_loan() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(10)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    {
        let mut mesh = shared.lock().unwrap();
        let health = mesh.begin_transmission(0).unwrap();
        mesh.finish_transmission(health, true);
        assert!(mesh.queue_operating_mode_reply(b"OM\x02reply", 0));
        let owner = mesh
            .begin_mode_reply_transmission(0)
            .expect("mode is otherwise eligible");
        mesh.finish_transmission(owner, false);
    }
    uart.enable_radio_capacity_control();
    uart.write_lock
        .lock()
        .unwrap()
        .radio_capacity
        .as_mut()
        .unwrap()
        .committed(Instant::now(), None, u16::MAX as usize);
    let mut tx = uart.try_clone_tx().unwrap().unwrap();
    tx.service_background_transmit().unwrap();
    assert!(!tx.transmit_ready());
    let error = tx.send_data(b"SDK").unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let mut byte = [0];
    assert!(
        peer.read(&mut byte).is_err(),
        "neither mode nor SDK bypasses owed airtime"
    );
    let mut mesh = shared.lock().unwrap();
    let owner = mesh
        .begin_mode_reply_transmission(0)
        .expect("quota refusal retains exact mode owner");
    mesh.finish_transmission(owner, false);
}
#[test]
#[cfg(unix)]
fn one_physical_quota_gates_both_mesh_reservation_and_sdk_offload() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(10)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    uart.enable_radio_capacity_control();
    uart.write_lock
        .lock()
        .unwrap()
        .radio_capacity
        .as_mut()
        .unwrap()
        .committed(Instant::now(), None, u16::MAX as usize);
    let mut tx = uart.try_clone_tx().unwrap().unwrap();
    tx.service_transmit().unwrap();
    assert!(!tx.transmit_ready());
    let error = tx.send_data(b"SDK").unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let mut mesh = shared.lock().unwrap();
    let transmission = mesh
        .begin_transmission(0)
        .expect("quota refusal retains the mesh owner");
    mesh.finish_transmission(transmission, false);
    let mut byte = [0];
    assert!(
        peer.read(&mut byte).is_err(),
        "no mesh or SDK bytes bypass the quota"
    );
}
#[test]
#[cfg(unix)]
fn cloned_uart_tx_services_pending_health_without_any_rx_bytes() {
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(200)).unwrap();
    let (uart, shared, expected) = recovery_uart_fixture(port);
    assert!(uart.rx_buf.is_empty());
    let mut tx = uart.try_clone_tx().unwrap().unwrap();
    let length = expected.len();
    let reader = std::thread::spawn(move || {
        let mut bytes = vec![0; length];
        peer.read_exact(&mut bytes).unwrap();
        // Keep the stable PTY peer alive through the writer's final
        // drain/ioctl; closing it immediately after read races EIO.
        (bytes, peer)
    });
    tx.service_transmit().unwrap();
    assert_eq!(reader.join().unwrap().0, expected);
    assert!(shared.lock().unwrap().begin_transmission(0).is_none());
}
