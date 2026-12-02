//! Completed legacy-374 owners and the captured late-sibling UART exchange.

use super::*;

#[cfg(target_os = "linux")]
pub(super) fn completed_legacy374_fixture(
    framing: bool,
) -> (UartComms, crate::rrls::Shared, serialport::TTYPort, Instant) {
    crate::telemetry_schema::initialize().unwrap();
    let fixture = include_bytes!("../fixtures/legacy374-settings-body.bin");
    // The captured RR v1 SETTINGS envelope's body, re-wrapped as RR v2.
    let settings_body = &fixture[4..fixture.len() - 4];
    let legacy_wire = crate::rrls::encode(10, settings_body);
    let legacy = &legacy_wire[..];
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_secs(1)).unwrap();
    let (mut uart, shared, _) = recovery_uart_fixture(port);
    {
        let mut mesh = shared.lock().unwrap();
        let health = mesh.begin_transmission(0).unwrap();
        mesh.finish_transmission(health, true);
        let mut ready = 1u32.to_le_bytes().to_vec();
        ready.extend(0u32.to_le_bytes());
        mesh.incoming(true, &crate::rrls::encode(7, &ready), 0);
        if framing {
            mesh.enable_settings_framing();
            assert!(mesh.queue_operating_mode_reply(settings_body, 0));
        } else {
            assert!(mesh.queue_settings(settings_body, 0));
        }
    }
    uart.write_lock.lock().unwrap().radio_capacity =
        Some(rfd_capacity::Capacity::new(32_000, 15, 16));
    if framing {
        uart.service_background_transmit().unwrap();
        let mut probe = vec![0; 56];
        peer.read_exact(&mut probe).unwrap();
        assert_eq!(
            crate::rrls::decode(&probe[4..]).map(|(kind, _)| kind),
            Some(15),
            "real negotiation probe"
        );
        assert_eq!(probe[5], 0x10);
        // No OFFER is supplied. The same actual framer must select Legacy
        // after its 750 ms completed-probe timeout, not an unnegotiated send.
        std::thread::sleep(Duration::from_millis(770));
    }
    let started = Instant::now();
    uart.service_background_transmit().unwrap();
    let mut actual = vec![0; legacy.len() + 4];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, build_raw_uart_command_frame(legacy).unwrap());
    assert_eq!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ordinary_service_credit_ms(),
        0,
        "whole legacy SETTINGS cannot fund the55ms ordinary bank"
    );
    (uart, shared, peer, started)
}
#[test]
#[cfg(target_os = "linux")]
fn legacy374_completed_mesh_owner_allows_fresh_canonical_control_without_funding_bank() {
    assert_legacy374_completed_control(false);
}
#[test]
#[cfg(target_os = "linux")]
fn negotiated_timeout_legacy374_completed_owner_allows_fresh_canonical_control() {
    assert_legacy374_completed_control(true);
}
#[cfg(target_os = "linux")]
pub(super) fn assert_legacy374_completed_control(framing: bool) {
    let (mut uart, shared, mut peer, started) = completed_legacy374_fixture(framing);
    let command = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        "GS",
        30_000,
        vec![14].into(),
    )
    .unwrap();
    let bytes = serialize::pack_packet(&command);
    let fixture = include_bytes!("../fixtures/legacy374-settings-body.bin");
    let legacy = crate::rrls::encode(10, &fixture[4..fixture.len() - 4]);
    assert!(
        !uart.transmit_ready_for(255, &legacy),
        "opaque SETTINGS is not a control beneficiary"
    );
    assert!(!uart.transmit_ready_for(255, b"\x61opaque"));
    let mut corrupt = bytes.to_vec();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(
        !uart.transmit_ready_for(255, &corrupt),
        "CRC corruption cannot claim the permit"
    );
    let deadline = started + Duration::from_millis(200);
    while !uart.transmit_ready_for(255, &bytes) {
        assert!(
            Instant::now() < deadline,
            "actual completed legacy374 owner still blocks after existing quiet"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        started.elapsed() >= Duration::from_millis(88),
        "new permit must wait for existing stopbit+quiet, not within-burst shortcut"
    );
    assert!(
        !uart
            .write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .ready_for(Instant::now(), None, true),
        "fixture must still be earlier than650−155ms"
    );
    let expected = {
        let mesh = shared.lock().unwrap();
        build_raw_uart_command_frame(&mesh.local_tx(false, &bytes, mesh.now()).unwrap().bytes)
            .unwrap()
    };
    uart.send_data_with_priority(&bytes, 255).unwrap();
    let mut actual = vec![0; expected.len()];
    peer.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected, "every original command byte preserved");
    assert!(
        !uart.transmit_ready_for(255, &bytes),
        "same-ID retry cannot borrow again"
    );
}
#[test]
#[cfg(target_os = "linux")]
fn completed_owner_keeps_all_owner_receipts_with_same_ack_for_and_distinct_nonces() {
    let (mut uart, shared, mut peer, _) = completed_legacy374_fixture(false);
    let ack_for = 0x3448f8465a7762b6u64;
    let frames = [("RF", 1u16), ("FC", 2), ("RF", 3)].map(|(sender, nonce)| {
        serialize::pack_packet(
            &Packet::new_with_nonce(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                sender,
                30_000,
                nonce,
                std::sync::Arc::from(ack_for.to_le_bytes()),
            )
            .unwrap(),
        )
    });
    assert!(frames[0] != frames[1] && frames[0] != frames[2]);
    for bytes in frames {
        assert_eq!(
            radio_packet_boundary_contract(254, &bytes),
            Some((ack_for, true))
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !uart.transmit_ready_for(254, &bytes) {
            assert!(
                Instant::now() < deadline,
                "another owner or nonce was semantically suppressed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let expected = {
            let mesh = shared.lock().unwrap();
            build_raw_uart_command_frame(&mesh.local_tx(false, &bytes, mesh.now()).unwrap().bytes)
                .unwrap()
        };
        uart.send_data_with_priority(&bytes, 254).unwrap();
        let mut actual = vec![0; expected.len()];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(
            actual, expected,
            "every distinct owner/nonce receipt must reach UART unchanged"
        );
    }
}
#[test]
#[cfg(target_os = "linux")]
fn late_sibling_actual_uart_captured117_and_metadata_limits() {
    crate::mode_suite!(Hitl);
    const CHILD: &str = "GS_LATE_SIBLING_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::legacy374::late_sibling_actual_uart_captured117_and_metadata_limits";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-late-sibling-{}.clock", std::process::id()));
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
    let set_clock = |n: u64| std::fs::write(&clock, n.to_string()).unwrap();
    let und = include_bytes!("../late_sibling_fixtures/und.bin").to_vec();
    let fc = include_bytes!("../late_sibling_fixtures/fc.bin").to_vec();
    for p in [&und, &fc] {
        assert!(is_radio_batch_command(255, p));
    }
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(30)).unwrap();
    let (mut uart, _, _) = recovery_uart_fixture(port);
    {
        let mut state = uart.write_lock.lock().unwrap();
        let mut cap = rfd_capacity::Capacity::new(64000, 15, 16);
        cap.committed(Instant::now(), Some(30000), 21);
        state.wire.committed(30000, 21, 115200);
        cap.drained_virtual(state.wire.stop_us());
        state.radio_capacity = Some(cap);
    }
    // Each captured SDK frame travels in the self-checked mesh envelope
    // (one marker byte) inside the 4-byte link header: 50 + 57 UART bytes
    // (SEDSnet 10 adds a 2-byte unstamped origin to each captured frame).
    let frame_len =
        |p: &[u8]| p.len() + RAW_UART_FRAME_HEADER_SIZE + crate::rrls::RR_SELF_CHECKED_OVERHEAD;
    let (und_len, fc_len) = (frame_len(&und), frame_len(&fc));
    assert_eq!(uart.command_batch_frame_len(255, &und), Some(und_len));
    assert_eq!(uart.command_batch_frame_len(255, &fc), Some(fc_len));
    set_clock(30001);
    uart.send_data_with_priority(&und, 255).unwrap();
    let mut first = vec![0; und_len];
    peer.read_exact(&mut first).unwrap();
    set_clock(30061);
    assert!(!uart.transmit_ready_for(255, &fc));
    assert!(uart.send_data_with_priority(&fc, 255).is_err());
    set_clock(30062);
    assert!(uart.transmit_ready_for(255, &fc));
    assert!(!uart.transmit_ready_for(255, &und));
    let ordered = serialize::pack_packet_with_reliable(
        &serialize::unpack_packet(&fc).unwrap(),
        serialize::ReliableHeader {
            flags: 0,
            seq: 7,
            ack: 0,
        },
    );
    assert!(!uart.transmit_ready_for(255, &ordered));
    assert!(
        uart.send_command_batch(&[(255, &und), (255, &fc)]).is_err(),
        "remainingone slot mustnotauthorizeanotherpair"
    );
    // Fully encoded routed bytes, rather than the canonical payload size,
    // determine the128B limit. Find a valid129B total in this SDKprofile.
    let oversized = (1..80)
        .find_map(|n| {
            [1u64, 128, 16384, 2097152, 268435456]
                .into_iter()
                .find_map(|ts| {
                    let endpoints = (0..n)
                        .map(|i| sedsnet::config::DataEndpoint(1000 + i))
                        .collect::<Vec<_>>();
                    let packet = Packet::new(
                        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                        &endpoints,
                        "GS",
                        ts,
                        std::sync::Arc::from([1u8]),
                    )
                    .ok()?;
                    let bytes = serialize::pack_packet(&packet).to_vec();
                    (uart.command_batch_frame_len(255, &bytes) == Some(129 - und_len))
                        .then_some(bytes)
                })
        })
        .expect("valid canonical routed sibling fixture one byte over the pair limit");
    assert!(und_len + uart.command_batch_frame_len(255, &oversized).unwrap() == 129);
    assert!(!uart.transmit_ready_for(255, &oversized));
    assert!(uart.send_data_with_priority(&oversized, 255).is_err());
    let mut probe = [0];
    assert!(
        peer.read(&mut probe).is_err(),
        "refusedmetadata/pair/129Brequests mustnotwriteanyprefix"
    );
    let mut worker_tx = uart.try_clone_tx().unwrap().unwrap();
    assert!(worker_tx.transmit_ready_for(255, &fc));
    worker_tx.send_data_with_priority(&fc, 255).unwrap();
    let mut second = vec![0; fc_len];
    peer.read_exact(&mut second).unwrap();
    let expected = |p: &[u8]| {
        let mesh = uart.recovery.as_ref().unwrap().lock().unwrap();
        build_raw_uart_command_frame(&mesh.local_tx(false, p, mesh.now()).unwrap().bytes).unwrap()
    };
    assert_eq!(first, expected(&und));
    assert_eq!(second, expected(&fc));
    assert!(!uart.transmit_ready_for(255, &und));
    assert!(!uart.transmit_ready_for(255, &fc));
    // The pair's air debt: (50+16) + (57+16) bytes at 15% of 64 kbit/s
    // (48 + 55 UART bytes and clear at 30145 before SEDSnet 10's origin).
    // (Under the 8-byte RR v1 envelope the same pair was 55+62 = 117 UART
    // bytes and cleared at 30156.)
    set_clock(30146);
    assert!(!uart.transmit_ready_for(255, &fc));
    set_clock(30147);
    assert!(uart.transmit_ready_for(255, &fc));
}
