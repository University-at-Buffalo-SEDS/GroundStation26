//! No ABORT copy on the radio once PILOT is open (to-do 774/358).

use super::*;

/// Rows 6, 7 and 8 of docs/station-command-repeats.md, on the real writer
/// with RF's turns heard: an unconfirmed operator Abort's sticky ABORT gap
/// copies and the early Aborted FLIGHT_STATE copies go before PILOT is open.
/// From PILOT on (abort_after_pilot) none goes, a standby RRLS's repeat is
/// dropped, and a new ABORT written after it (a press after PILOT) goes once,
/// with no copies.
#[test]
#[cfg(target_os = "linux")]
fn no_abort_copy_goes_on_the_radio_once_pilot_is_due() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_ABORT_AFTER_PILOT_RADIO_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_after_pilot::no_abort_copy_goes_on_the_radio_once_pilot_is_due";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-abort-after-pilot-{}.clock", std::process::id()));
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
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let pack = |name: &str, endpoint: &str, payload: &[u8], ts: u64| {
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
    let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:P", 1);
    let late = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:L", 2);
    let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15], 1);
    let rf_frame = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("GPS_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "RF",
            1,
            std::sync::Arc::from([0u8; 16]),
        )
        .unwrap(),
    )
    .to_vec();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    // An operator Abort the rocket has not confirmed, written at 30000.
    crate::abort_after_pilot::set_ended_for_test(false);
    set_abort_sticky_owed(true);
    ABORT_GAP_COPIES
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .note_written(
            serialize::unpack_packet(&abort).unwrap().packet_id(),
            &abort,
            30_000,
        );
    ABORT_STATE_BURST
        .lock()
        .unwrap()
        .get_or_insert_with(Default::default)
        .note_written(30_000, &aborted);
    AV_BAY_ABORT_SHOWN.store(0, std::sync::atomic::Ordering::Release);
    // A standby RRLS heard the station's ABORT.
    RRLS_ABORT_REPEAT.lock().unwrap().note_heard(
        serialize::unpack_packet(&abort).unwrap().packet_id(),
        &abort,
        30_000,
    );
    const PILOT_DUE: u64 = 30_600;
    const LATE_PRESS: u64 = 30_700;
    let count =
        |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).filter(|w| *w == frame).count();
    let mut buf = [0u8; 2048];
    let (mut before, mut after) = ((0, 0), (0, 0));
    let mut late_writes = 0;
    for now in (30_000u64..32_000).step_by(5) {
        std::fs::write(&clock, now.to_string()).unwrap();
        if now == PILOT_DUE {
            crate::abort_after_pilot::set_ended_for_test(true);
            drop_abort_repeats();
            assert!(
                RRLS_ABORT_REPEAT
                    .lock()
                    .unwrap()
                    .take_due(now, 1, false)
                    .is_none(),
                "the RRLS repeat is dropped"
            );
        }
        if now % 200 < 90 {
            note_air_rx_now();
            note_heard_frame(&rf_frame);
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        if now == LATE_PRESS {
            uart.send_data_with_priority(&late, 255).unwrap();
        }
        uart.service_transmit().unwrap();
        let mut bytes = Vec::new();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        let seen = (
            count(&bytes, b"SEDS_MANUAL_ABORT_V1:P"),
            count(&bytes, &aborted),
        );
        let into = if now < PILOT_DUE {
            &mut before
        } else {
            &mut after
        };
        into.0 += seen.0;
        into.1 += seen.1;
        late_writes += count(&bytes, b"SEDS_MANUAL_ABORT_V1:L");
    }
    assert!(
        before.0 >= 2 && before.1 >= 2,
        "before PILOT: {} ABORT copies, {} FLIGHT_STATE=15 copies",
        before.0,
        before.1
    );
    assert_eq!(
        after,
        (0, 0),
        "after PILOT: ABORT and FLIGHT_STATE=15 copies"
    );
    assert_eq!(late_writes, 1, "a press after PILOT is written once");
    assert!(!abort_sticky_owed());
}
