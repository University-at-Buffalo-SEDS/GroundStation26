//! Abort copies in heard gaps and resend timing.

use super::*;

/// Heard frames are told apart by SEDSnet source: the station's open no
/// AV-bay turn, the RRLS's are neither, and a plain frame whose header does
/// not decode is the AV bay's (only the AV bay writes plain frames on the
/// air; cons-b fullnet: 60% of RF's bursts carried only compact or fragment
/// frames). Port of 1ab9ce2 / 185b3b9.
#[test]
fn heard_frames_are_classified_by_source() {
    crate::telemetry_schema::initialize().unwrap();
    let frame = |sender: &str| {
        serialize::pack_packet(
            &Packet::new_with_nonce(
                sedsnet::config::DataType::ReliableAck,
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                sender,
                30_000,
                1,
                std::sync::Arc::from(7u64.to_le_bytes()),
            )
            .unwrap(),
        )
    };
    use rfd_capacity::HeardSource;
    assert_eq!(heard_frame_source(&frame("GS")), Some(HeardSource::Station));
    assert_eq!(heard_frame_source(&frame("RF")), Some(HeardSource::AvBay));
    assert_eq!(heard_frame_source(&frame("FC")), Some(HeardSource::AvBay));
    assert_eq!(heard_frame_source(&frame("RRLS")), None);
    let wrap = crate::rrls::encode;
    assert_eq!(
        heard_frame_source(&wrap(5, &frame("GS"))),
        Some(HeardSource::Station)
    );
    assert_eq!(
        heard_frame_source(&wrap(6, &frame("VB"))),
        Some(HeardSource::Station)
    );
    assert_eq!(heard_frame_source(&wrap(2, &frame("RF"))), None);
    assert_eq!(heard_frame_source(&wrap(11, &frame("RRLS"))), None);
    assert_eq!(
        heard_frame_source(&[0x42, 0x07, 0x99, 0x13, 0x00]),
        Some(HeardSource::AvBay)
    );
}
/// R30 fullnet: ABORT re-sends went 0.5-1.1 s apart under 30% loss: they
/// waited for the SDK's 400 ms timer and then for a gap the station heard,
/// and FC latches only on ABORT. A copy now goes in every young gap after
/// an RF burst the station heard: at most 220 ms apart while bursts are
/// heard, at most one per gap, never on RF's air (a gap is never
/// predicted), until every owner acknowledged it or 4.8 s passed.
#[test]
fn an_abort_goes_again_in_every_heard_gap() {
    let (sent, _) = abort_copy_times(|_| true, u64::MAX);
    assert!(sent.len() >= 20, "copies at {sent:?}");
    let mut previous = 0;
    for at in &sent {
        assert!(
            at - previous <= 220,
            "copies {} ms apart at +{at}: {sent:?}",
            at - previous
        );
        previous = *at;
    }
    assert!(*sent.last().unwrap() < ABORT_GAP_COPY_WINDOW_MS, "{sent:?}");
    // Half of RF's bursts unheard: one copy per heard gap, none in between.
    let (sent, _) = abort_copy_times(|k| k % 2 == 0, u64::MAX);
    let mut per_turn = std::collections::BTreeMap::new();
    for at in &sent {
        *per_turn.entry((10_000 + at - 9_000) / 200).or_insert(0) += 1;
    }
    assert!(
        per_turn.values().all(|n| *n == 1),
        "more than one copy in a gap: {sent:?}"
    );
    assert!(
        per_turn.keys().all(|k| k % 2 == 0),
        "a copy outside a heard gap: {sent:?}"
    );
    // Every owner acknowledged it after 700 ms: no copy after that.
    let (acked, _) = abort_copy_times(|_| true, 700);
    assert!(acked.iter().all(|at| *at < 700), "{acked:?}");
}
/// R2-range: RF and PB (which take an Abort only from FLIGHT_STATE)
/// waited 3.3 s for the Aborted FLIGHT_STATE while ABORT gap copies kept
/// going. Under the turn gate, every ABORT gap copy write carries the
/// station's owed Aborted FLIGHT_STATE, right behind the ABORT and within
/// the turn's write share; once it is no longer owed (every AV-bay board
/// reads Aborted, or Reset) the copies go alone.
#[test]
#[cfg(target_os = "linux")]
fn every_abort_gap_copy_carries_the_owed_aborted_flight_state() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_ABORT_GAP_STATE_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_gap::every_abort_gap_copy_carries_the_owed_aborted_flight_state";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-abort-gap-state-{}.clock", std::process::id()));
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
    let pack = |name: &str, endpoint: &str, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                1,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:G");
    let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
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
    // The Abort and its FLIGHT_STATE=15 were written at 30000.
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
    // No early FLIGHT_STATE copies of their own here: only what rides along.
    AV_BAY_ABORT_SHOWN.store(0b111, std::sync::atomic::Ordering::Release);
    set_abort_gap_flight_state(Some(
        serialize::unpack_packet(&aborted).unwrap().packet_id(),
    ));
    let marker = b"SEDS_MANUAL_ABORT_V1:G";
    let has = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);
    let has_abort = |bytes: &[u8]| bytes.windows(marker.len()).any(|w| w == marker);
    // The turn's write share at the UART rate, less the join reserve.
    let share = 30 * 115_200 / 10 / 1_000 - rfd_capacity::TURN_JOIN_RESERVE_BYTES as usize;
    let mut buf = [0u8; 2048];
    let (mut owed_copies, mut alone_copies) = (0, 0);
    for now in (30_000u64..31_400).step_by(5) {
        if now == 30_700 {
            // Every AV-bay board reads Aborted (or Reset): no longer owed.
            set_abort_gap_flight_state(None);
        }
        std::fs::write(&clock, now.to_string()).unwrap();
        if now % 200 < 90 {
            note_air_rx_now();
            note_heard_frame(&rf_frame);
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        uart.service_transmit().unwrap();
        let mut bytes = Vec::new();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        if !has_abort(&bytes) {
            continue;
        }
        if now < 30_700 {
            assert!(
                has(&bytes, &aborted),
                "an ABORT gap copy at {now} without the owed FLIGHT_STATE=15"
            );
            let a = bytes
                .windows(marker.len())
                .position(|w| w == marker)
                .unwrap();
            let f = bytes
                .windows(aborted.len())
                .position(|w| w == &aborted[..])
                .unwrap();
            assert!(a < f, "FLIGHT_STATE=15 rides behind the ABORT at {now}");
            assert!(
                bytes.len() <= share,
                "the pair ({} B) exceeds the turn write share ({share} B)",
                bytes.len()
            );
            owed_copies += 1;
        } else {
            assert!(
                !has(&bytes, &aborted),
                "FLIGHT_STATE=15 rode along at {now} after it was no longer owed"
            );
            alone_copies += 1;
        }
    }
    assert!(
        owed_copies >= 2 && alone_copies >= 2,
        "copies: owed {owed_copies}, alone {alone_copies}"
    );
}
/// The station's write order in a heard gap, on the real writer: the
/// ABORT copy is first, ahead of HEALTH and the FLIGHT_STATE=15 copies.
/// With no turn gate (no turns), the writer sends no ABORT copy at all:
/// the SDK's re-sends are the only copies.
#[test]
#[cfg(target_os = "linux")]
fn the_abort_copy_leads_the_heard_gap_and_falls_back_without_turns() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_ABORT_GAP_COPY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_gap::the_abort_copy_leads_the_heard_gap_and_falls_back_without_turns";
    let Some(variant) = std::env::var_os(CHILD) else {
        for variant in ["turns", "no-turns"] {
            let clock = std::env::temp_dir().join(format!(
                "gs-abort-gap-{variant}-{}.clock",
                std::process::id()
            ));
            std::fs::write(&clock, "30000").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, variant)
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIMULATED_SERIAL_PTY", "1")
                .env_remove("GS_RADIO_TURN_TAKING")
                .output()
                .unwrap();
            let _ = std::fs::remove_file(clock);
            assert!(
                output.status.success(),
                "{variant}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    };
    let turns = variant == "turns";
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let pack = |name: &str, endpoint: &str, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                1,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:Q");
    let aborted = pack("FLIGHT_STATE", "FLIGHT_STATE", &[15]);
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
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16);
        if turns {
            capacity = capacity.with_turn_period(200);
            capacity.enable_turn_gate();
        }
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    // The Abort was written at 30000: its ABORT copies and FLIGHT_STATE
    // copies are due; HEALTH falls due in the same gap.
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
    let mut buf = [0u8; 2048];
    let mut writes: Vec<(u64, Vec<u8>)> = Vec::new();
    for now in (30_000u64..31_000).step_by(5) {
        std::fs::write(&clock, now.to_string()).unwrap();
        // RF's turn: on air 0-90 ms of every 200 ms period, heard (frames
        // from RF, classified as AV-bay air).
        if now % 200 < 90 {
            note_air_rx_now();
            note_heard_frame(&rf_frame);
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        uart.service_transmit().unwrap();
        let mut bytes = Vec::new();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        if !bytes.is_empty() {
            writes.push((now, bytes));
        }
    }
    let marker = b"SEDS_MANUAL_ABORT_V1:Q";
    let has_abort = |bytes: &[u8]| bytes.windows(marker.len()).any(|w| w == marker);
    let abort_writes: Vec<u64> = writes
        .iter()
        .filter(|(_, b)| has_abort(b))
        .map(|(at, _)| *at)
        .collect();
    if !turns {
        assert!(
            abort_writes.is_empty(),
            "no turns: no ABORT gap copies, got {abort_writes:?}"
        );
        return;
    }
    assert!(abort_writes.len() >= 3, "ABORT copies at {abort_writes:?}");
    for (at, bytes) in &writes {
        if has_abort(bytes) {
            // First in its write: the ABORT starts the first frame written.
            let first_frame_end = bytes
                .windows(2)
                .skip(1)
                .position(|w| w == [0xa6, 0x5b] || w == [0xa5, 0x5a])
                .map_or(bytes.len(), |p| p + 1);
            assert!(
                has_abort(&bytes[..first_frame_end]),
                "the ABORT is not first at {at}: {bytes:02x?}"
            );
            // RF's air was last heard at 85 ms into the turn; the gate's quiet
            // time here (no profile) is TURN_QUIET_MS.
            assert!(
                at % 200 >= 85 + rfd_capacity::TURN_QUIET_MS
                    && at % 200 <= 85 + MESH_CONTROL_GAP_WINDOW_MS,
                "ABORT copy outside the young gap at {at}"
            );
        }
    }
}
/// range fullnet: RF first heard the Abort's FLIGHT_STATE=15 1.7 s after the
/// press, because each lost copy cost a 400 ms resend. With the first copy
/// lost, RF now hears an early copy before 400 ms whatever the write's
/// phase in RF's turn; copies stop once the AV bay shows the Abort.
#[test]
fn rf_hears_the_abort_flight_state_before_400_ms_when_the_first_copy_is_lost() {
    // The burst's "the AV bay shows the Abort" mask is one per process,
    // and any concurrent test whose boards read back Aborted sets it,
    // which stopped every copy here. A process of its own runs it alone.
    const CHILD: &str = "GS_ABORT_STATE_HEARD_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_gap::rf_hears_the_abort_flight_state_before_400_ms_when_the_first_copy_is_lost";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let state = |value: u8, stamp: u64| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
                "GS",
                stamp,
                std::sync::Arc::from([value]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let aborted = state(15, 7);
    // RF's air: a burst of at most about 108 ms at the start of each 200 ms
    // turn; the station's gap opens 30 ms after it.
    let station_gap = |t: u64| t % 200 >= 138;
    for phase in 0..200u64 {
        let mut burst = AbortStateBurst::default();
        assert!(burst.note_written(phase, &aborted));
        // The write itself is lost; the next reliable resend is at +400 ms.
        // A due copy waits for the station's gap (the writer refuses it
        // until then), and RF hears it there.
        let mut pending = None;
        let mut heard = None;
        for t in phase..phase + 400 {
            if pending.is_none() {
                pending = burst.take_due(t);
            }
            if pending.is_some() && station_gap(t) && heard.is_none() {
                heard = Some(t - phase);
            }
        }
        assert!(heard.is_some_and(|ms| ms < 400), "phase {phase}: {heard:?}");
    }
    // Once per packet; never for other values; stops when the AV bay shows it.
    let mut burst = AbortStateBurst::default();
    assert!(!burst.note_written(0, &state(1, 8)));
    assert!(burst.note_written(0, &aborted));
    assert!(
        !burst.note_written(5, &aborted),
        "the same packet schedules once"
    );
    for board in 0..3 {
        note_board_abort_shown(board);
    }
    assert!(
        burst.take_due(500).is_none(),
        "the AV bay shows the Abort: no more copies"
    );
}
/// range4 fullnet: ABORT went out of turn and the SDK re-sent it every
/// 400 ms, two of RF's 200 ms turns, so a press that landed in RF's burst
/// put every copy in RF's burst: all 6 copies of one Abort lost, and the
/// FC status they hit 4 times. Pressed at any phase of RF's turn with RF
/// bursting, at least one of the first 2 re-sends now lands outside RF's
/// air, for any jitter drawn.
#[test]
fn an_abort_resend_lands_outside_rf_air_at_every_press_phase() {
    // RF's air: up to about 108 ms at the start of each 200 ms turn; the
    // station's gap opens 30 ms after it. A write lasts about 10 ms.
    let rf_air = |t: u64| t % 200 < 108;
    let gap_open = |t: u64| t % 200 >= 138 && t % 200 < 170;
    for draw in [0u64, 7, 13, 20, 1_000] {
        for phase in 0..200u64 {
            let mut copies = AbortCopies::default();
            let id = 77;
            assert_eq!(
                copies.decide(id, phase, true, gap_open(phase), |_| 0),
                AbortWrite::Now,
                "the first copy goes at once"
            );
            copies.note_written(id);
            let mut outside = 0;
            for resend in [phase + 400, phase + 800] {
                let mut t = resend;
                loop {
                    match copies.decide(id, t, true, gap_open(t), |limit| draw % limit) {
                        AbortWrite::Hold => t += 1,
                        _ => break,
                    }
                    assert!(
                        t < resend + 400,
                        "phase {phase}: a re-send waited a whole retry interval"
                    );
                }
                copies.note_written(id);
                if (t..t + 10).all(|x| !rf_air(x)) {
                    outside += 1;
                }
            }
            assert!(
                outside >= 1,
                "draw {draw} phase {phase}: both re-sends met RF's air"
            );
        }
    }
}
/// With RF silent or gone (no turns), a re-send never waits for a turn
/// that does not exist: it leaves on the SDK's 400 ms timer plus a small
/// jitter. A new packet's first copy always goes at once.
#[test]
fn with_rf_silent_an_abort_resend_leaves_at_about_400_ms() {
    for draw in [0u64, 19, 39, 1_000] {
        let mut copies = AbortCopies::default();
        assert_eq!(copies.decide(5, 0, false, true, |_| 0), AbortWrite::Now);
        copies.note_written(5);
        let mut t = 400;
        while copies.decide(5, t, false, true, |limit| draw % limit) == AbortWrite::Hold {
            t += 1;
        }
        assert!((400..=440).contains(&t), "draw {draw}: re-sent at {t}");
        copies.note_written(5);
        assert_eq!(
            copies.decide(6, t, true, false, |_| 0),
            AbortWrite::Now,
            "a new Abort goes at once, mid-turn too"
        );
    }
}
/// The station's SDK writer wraps every frame in the RR envelope before the
/// turn gate. ABORT must be recognized on the SDK frame, not on the wrapped
/// bytes, or it waits for the station's turn (range fullnet: 0.4-1.5 s).
#[test]
#[cfg(target_os = "linux")]
fn an_abort_through_the_mesh_wrapped_sdk_writer_is_never_held() {
    const CHILD: &str = "GS_TURN_ABORT_WRAPPED_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_gap::an_abort_through_the_mesh_wrapped_sdk_writer_is_never_held";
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
    let pack = |name: &str, endpoint: &str, payload: &[u8]| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint(endpoint)],
                "GS",
                1,
                std::sync::Arc::from(payload),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let abort = pack("ABORT", "ABORT", b"SEDS_MANUAL_ABORT_V1:K");
    let ordinary = pack("FLIGHT_STATE", "FLIGHT_STATE", &[1]);
    let (_peer, port) = serialport::TTYPort::pair().unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 100, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    // The AV bay is mid-turn and the direct path is up.
    let now = mesh.lock().unwrap().now();
    mesh.lock()
        .unwrap()
        .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
    note_air_rx_now();
    assert!(
        uart.send_data_with_priority(&ordinary, 16).is_err(),
        "ordinary data waits for the station's gap"
    );
    note_air_rx_now();
    uart.send_data_with_priority(&abort, 255)
        .expect("ABORT goes at once");
}
/// A time sync frame anywhere in a station bundle gets the bundle's
/// transmit-complete stamp, not only the bundle's first (classifying) frame.
#[test]
fn every_record_of_a_written_bundle_is_stamped_on_completion() {
    crate::telemetry_schema::initialize().unwrap();
    sedsnet::wire_bundle::set_node_table(&crate::types::SEDS_NODE_TABLE);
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
    let first = pack("FLIGHT_STATE", "FLIGHT_STATE", 1, &[1]);
    let second = pack("AV_BAY_UNDERGLOW", "AV_BAY_UNDERGLOW_OWNER", 2, &[1]);
    let records: Vec<&[u8]> = vec![&first, &second];
    let bundle = sedsnet::wire_bundle::pack_bundle(&records).unwrap();
    let stamped = sdk_wire_frames(&first, &bundle);
    assert_eq!(stamped, vec![first.clone(), second.clone()]);
    // A plain frame is stamped as itself.
    assert_eq!(sdk_wire_frames(&second, &second), vec![second.clone()]);
}
