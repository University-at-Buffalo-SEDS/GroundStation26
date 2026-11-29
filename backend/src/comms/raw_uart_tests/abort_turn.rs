//! Health cadence and Abort FLIGHT_STATE placement within the air turn.

use super::*;

/// The station's air-turn gate holds ordinary frames until its turn. RR
/// mesh control takes the turn gap too, never RF's burst ("turns": in the
/// confirm6 fullnet an out-of-turn HEALTH cut off RF's Abort reply), and
/// waits at most MESH_CONTROL_TURN_HOLD_MS when no gap comes ("chatty").
/// With no AV-bay air heard ("silent") it keeps its 500 ms cadence. Every
/// HEALTH gap stays far inside the 2 s HEALTH leases.
#[test]
#[cfg(target_os = "linux")]
fn health_leaves_every_500_ms_while_the_turn_gate_holds_ordinary_frames() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_TURN_HEALTH_PTY_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_turn::health_leaves_every_500_ms_while_the_turn_gate_holds_ordinary_frames";
    let Some(variant) = std::env::var_os(CHILD) else {
        for variant in ["turns", "turns-late", "chatty", "silent"] {
            let clock = std::env::temp_dir().join(format!(
                "gs-turn-health-{variant}-{}.clock",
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
    let chatty = variant == "chatty";
    let turns = variant.to_str().is_some_and(|v| v.starts_with("turns"));
    // turns-late: HEALTH falls due late in a gap the station left unused.
    let offset: u64 = if variant == "turns-late" { 120 } else { 0 };
    // RF's turn: 90 ms of air from the start of every 200 ms period.
    let in_burst = |now: u64| (now + 200 - offset) % 200 < 90;
    let phase = |at: u64| (at + 200 - offset) % 200;
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
    let ordinary = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "GS",
            1,
            std::sync::Arc::from([1u8]),
        )
        .unwrap(),
    )
    .to_vec();
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        // The shipped profile's air: 200 ms turns, gate as on the station.
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    assert!(
        uart.write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .is_some_and(|cap| cap.turn_gated()),
        "the station's direct link runs with the turn gate on"
    );
    let mut writes = Vec::new();
    let mut ordinary_open = 0;
    let mut ordinary_ready = Vec::new();
    let mut buf = [0u8; 512];
    for now in (30_000u64..36_000).step_by(5) {
        std::fs::write(&clock, now.to_string()).unwrap();
        if chatty || (turns && in_burst(now)) {
            // AV-bay air every 5 ms (chatty: the 20 ms quiet gap never
            // comes). The direct path is up (RF's window advertisements),
            // so the primary is not relaying.
            note_air_rx_now();
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        if uart.transmit_ready_for(16, &ordinary) {
            ordinary_open += 1;
            ordinary_ready.push(now);
        }
        uart.service_transmit().unwrap();
        if matches!(peer.read(&mut buf), Ok(n) if n > 0) {
            writes.push(now);
            while matches!(peer.read(&mut buf), Ok(n) if n > 0) {}
        }
    }
    if chatty {
        assert_eq!(
            ordinary_open, 0,
            "ordinary frames wait for the AV bay's gap"
        );
    }
    if turns {
        // The gap opens once RF's air has been quiet for the gate's quiet
        // time; HEALTH never meets RF's air (or its last 10 ms).
        // and only while the gap is young (before RF's next turn).
        let in_air: Vec<_> = writes
            .iter()
            .filter(|at| phase(**at) < 100 || phase(**at) > 90 + MESH_CONTROL_GAP_WINDOW_MS + 5)
            .collect();
        assert!(
            in_air.is_empty(),
            "HEALTH written during RF's turn at {in_air:?}: {writes:?}"
        );
        // HEALTH does not spend the gap: the turn's own write (an Abort
        // re-send, ordinary frames) still has it once HEALTH's own air
        // packet is over, not only by joining that packet.
        let spent: Vec<_> = writes
            .iter()
            .filter(|at| {
                !ordinary_ready
                    .iter()
                    .any(|t| *t >= *at + 40 && *t < *at - phase(**at) + 200)
            })
            .collect();
        assert!(
            spent.is_empty(),
            "HEALTH at {spent:?} took the station's gap: ordinary ready at {ordinary_ready:?}"
        );
    }
    // Silent: the 500 ms cadence. Turns: plus at most one turn period.
    // Chatty: plus at most the hold bound.
    let bound = if turns {
        520 + 200
    } else if chatty {
        520 + MESH_CONTROL_TURN_HOLD_MS
    } else {
        520
    };
    assert!(writes.len() >= 8, "HEALTH writes at {writes:?}");
    let mut previous = 30_000;
    for at in &writes {
        assert!(
            at - previous <= bound,
            "HEALTH gap {}ms at {at}: {writes:?}",
            at - previous
        );
        assert!(
            at - previous < 2_000 / 2,
            "HEALTH gap {}ms must stay well inside the 2 s leases",
            at - previous
        );
        previous = *at;
    }
    assert!(
        36_000 - previous <= bound,
        "HEALTH stopped at {previous}: {writes:?}"
    );
}
/// R30: with HEALTH held for the station's gap during RF's burst, an
/// Abort's FLIGHT_STATE=15 written right after its out-of-turn ABORT
/// left only with the held HEALTH in the next gap (+256 ms, +292 ms).
/// Both the ABORT and its FLIGHT_STATE=15 must reach the wire at once.
#[test]
#[cfg(target_os = "linux")]
fn abort_flight_state_is_not_held_behind_health_in_rf_burst() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_ABORT_STATE_BURST_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_turn::abort_flight_state_is_not_held_behind_health_in_rf_burst";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-abort-state-{}.clock", std::process::id()));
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
    let in_burst = |now: u64| now % 200 < 90;
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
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
    let abort = pack("ABORT", "ABORT", 7, b"SEDS_MANUAL_ABORT_V1:K");
    let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 7, &[15]);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let mut buf = [0u8; 1024];
    let mut drain = |peer: &mut serialport::TTYPort| {
        let mut n_total = 0;
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            n_total += n;
        }
        n_total
    };
    // Run turns until HEALTH is held inside RF's burst: a HEALTH is due
    // (500 ms cadence) and the gate holds it.
    let mut abort_at = None;
    for now in (30_000u64..33_000).step_by(5) {
        std::fs::write(&clock, now.to_string()).unwrap();
        if in_burst(now) {
            note_air_rx_now();
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        uart.service_transmit().unwrap();
        let wrote = drain(&mut peer) > 0;
        if in_burst(now)
            && now % 200 >= 20
            && now > 31_000
            && !wrote
            && uart.write_lock.lock().unwrap().mesh_control_held.is_some()
        {
            abort_at = Some(now);
            break;
        }
    }
    let now = abort_at.expect("a HEALTH held inside RF's burst");
    // The Abort: ABORT, then its FLIGHT_STATE=15, as the SDK hands them.
    note_air_rx_now();
    uart.send_data_with_priority(&abort, 255)
        .expect("the ABORT goes at once");
    assert!(drain(&mut peer) > 0, "ABORT on the wire");
    let mut sent = uart.send_data_with_priority(&state, 254).is_ok();
    uart.service_transmit().unwrap();
    let mut waited = 0;
    while !sent && waited < 5 {
        waited += 5;
        std::fs::write(&clock, (now + waited).to_string()).unwrap();
        note_air_rx_now();
        uart.service_transmit().unwrap();
        sent = uart.send_data_with_priority(&state, 254).is_ok();
    }
    assert!(
        sent,
        "the Abort's FLIGHT_STATE=15 waited for the gap behind HEALTH"
    );
    assert!(
        drain(&mut peer) > 0,
        "FLIGHT_STATE=15 on the wire within 5 ms"
    );
}
/// T30 fullnet: an Abort's FLIGHT_STATE=15 left 343 ms after its ABORT
/// (behind a held BOARD_RECOVERY_REQUEST, then the next gap), and its
/// copies were held at control capacity. With RF on air (the gate closed)
/// an out-of-turn ABORT takes its FLIGHT_STATE=15 in the same write, and
/// while the Abort is active no copy or re-send of FLIGHT_STATE=15 is held
/// at control capacity: it is paced as the ABORT is.
#[test]
#[cfg(target_os = "linux")]
fn abort_takes_its_flight_state_in_the_same_write_with_the_gate_closed() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_ABORT_PAIR_CHILD";
    const NAME: &str = "comms::raw_uart_tests::abort_turn::abort_takes_its_flight_state_in_the_same_write_with_the_gate_closed";
    if std::env::var_os(CHILD).is_none() {
        let clock =
            std::env::temp_dir().join(format!("gs-abort-pair-{}.clock", std::process::id()));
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
    let in_burst = |now: u64| now % 200 < 90;
    crate::telemetry_schema::initialize().unwrap();
    let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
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
    let abort = pack("ABORT", "ABORT", 9, b"SEDS_MANUAL_ABORT_V1:K");
    let state = pack("FLIGHT_STATE", "FLIGHT_STATE", 9, &[15]);
    let (mut peer, port) = serialport::TTYPort::pair().unwrap();
    peer.set_timeout(Duration::from_millis(1)).unwrap();
    let (mut uart, mesh, _) = recovery_uart_fixture(port);
    {
        let mut capacity = rfd_capacity::Capacity::new(64000, 15, 16).with_turn_period(200);
        capacity.enable_turn_gate();
        uart.write_lock.lock().unwrap().radio_capacity = Some(capacity);
    }
    uart.enable_radio_capacity_control();
    let mut buf = [0u8; 4096];
    let mut drain = |peer: &mut serialport::TTYPort| {
        let mut out = Vec::new();
        while let Ok(n) = peer.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    };
    let contains = |bytes: &[u8], frame: &[u8]| bytes.windows(frame.len()).any(|w| w == frame);
    // Turns with RF until the Abort lands inside RF's burst (gate closed).
    let mut now = 30_000u64;
    loop {
        std::fs::write(&clock, now.to_string()).unwrap();
        if in_burst(now) {
            note_air_rx_now();
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        uart.service_transmit().unwrap();
        drain(&mut peer);
        if now > 30_600 && in_burst(now) && now % 200 >= 30 {
            break;
        }
        now += 5;
    }
    assert!(
        !uart
            .write_lock
            .lock()
            .unwrap()
            .radio_capacity
            .as_ref()
            .unwrap()
            .turn_gap_open(Instant::now(), Some(now))
    );
    assert!(uart.supports_abort_pair());
    uart.send_tracked_counted(&[(255, &abort[..]), (255, &state[..])], &[])
        .expect("the Abort's pair goes at once, out of turn");
    let written = drain(&mut peer);
    assert!(contains(&written, &abort), "ABORT on the wire");
    assert!(
        contains(&written, &state),
        "FLIGHT_STATE=15 in the ABORT's write"
    );
    // The Abort stays active: copies and the SDK's 400 ms re-sends of
    // FLIGHT_STATE=15 are never held at control capacity.
    GATE_REFUSALS_FOR_TEST.with(|seen| seen.borrow_mut().clear());
    let start = now;
    let mut state_writes = 0;
    while now < start + 2_000 {
        now += 5;
        std::fs::write(&clock, now.to_string()).unwrap();
        if in_burst(now) {
            note_air_rx_now();
            mesh.lock()
                .unwrap()
                .incoming(true, b"RS\x01\x00\x00\x00\x00\x00\x00", now);
        }
        uart.service_transmit().unwrap();
        if (now - start) % 400 == 0 {
            let _ = uart.send_data_with_priority(&state, 255);
        }
        if contains(&drain(&mut peer), &state) {
            state_writes += 1;
        }
    }
    assert!(
        state_writes >= 2,
        "FLIGHT_STATE=15 copies and re-sends went out: {state_writes}"
    );
    let held: Vec<_> = GATE_REFUSALS_FOR_TEST.with(|seen| seen.borrow().clone());
    assert!(
        !held
            .iter()
            .any(|(gate, flight_state)| *flight_state && *gate == "control_capacity"),
        "FLIGHT_STATE=15 held at control capacity: {held:?}"
    );
}
/// ABORT is never held for a turn, also when the radio writer pairs it
/// with another command (the levers fullnet: an operator ABORT sent as a
/// command pair waited 344 ms for the station's gap).
#[test]
fn abort_is_never_held_on_any_writer_path() {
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
    let command = pack("FLIGHT_COMMAND", "FLIGHT_CONTROLLER", &[1]);
    let other = pack("AV_BAY_UNDERGLOW", "AV_BAY_UNDERGLOW_OWNER", &[1]);
    assert!(!command_pair_bypasses_turn(&[
        (255, &command),
        (255, &other)
    ]));
    assert!(command_pair_bypasses_turn(&[
        (255, &command),
        (255, &abort)
    ]));
    assert!(command_pair_bypasses_turn(&[
        (255, &abort),
        (255, &command)
    ]));
    // The single-frame SDK writer and its precheck: the frame itself.
    assert!(is_abort_frame(&abort));
    assert!(!is_abort_frame(&command));
    // The same ABORT as a side-transport FULL frame (templated: template
    // ID first) and then as a compact frame naming that template: both
    // are ABORT for every classifier (writer turn, radio priority).
    let sdt = crate::side_frame_test_support::side_frame;
    let template_id = 0x1234_5678u32;
    let mut full = Vec::new();
    let mut id = template_id as u64;
    loop {
        let b = (id & 0x7f) as u8;
        id >>= 7;
        if id == 0 {
            full.push(b);
            break;
        }
        full.push(b | 0x80);
    }
    let compact_body = {
        let mut b = vec![0u8];
        b.extend_from_slice(&full);
        b.extend_from_slice(&[1, 2, 3]);
        b
    };
    full.extend_from_slice(&abort);
    let full = sdt(1, &full);
    let compact = sdt(2, &compact_body);
    assert!(is_abort_frame(&full), "a FULL-framed ABORT is an ABORT");
    assert!(
        is_abort_frame(&compact),
        "a compact ABORT naming its template is an ABORT"
    );
    assert!(
        crate::telemetry_task::radio_abort_frame_for_test(&full)
            && crate::telemetry_task::radio_abort_frame_for_test(&compact),
        "the radio writer's priority sees the same ABORTs"
    );
    assert!(!is_abort_frame(&sdt(1, &{
        let mut b = vec![0x55];
        b.extend_from_slice(&command);
        b
    })));
    // The mesh writer: an ABORT wrapped as AV-bay data, alone or coalesced
    // with HEALTH, goes at once; ordinary data with HEALTH waits.
    let wrap = crate::rrls::encode;
    let health = wrap(0, &[0; 9]);
    for held_long_enough in [false, true] {
        assert!(mesh_write_bypasses_turn(
            &wrap(5, &abort),
            None,
            held_long_enough
        ));
        assert!(mesh_write_bypasses_turn(
            &wrap(2, &abort),
            None,
            held_long_enough
        ));
        assert!(mesh_write_bypasses_turn(
            &health,
            Some(&wrap(5, &abort)),
            held_long_enough
        ));
        assert!(mesh_write_bypasses_turn(
            &wrap(5, &abort),
            Some(&health),
            held_long_enough
        ));
        assert!(!mesh_write_bypasses_turn(
            &wrap(5, &command),
            None,
            held_long_enough
        ));
        assert!(!mesh_write_bypasses_turn(
            &health,
            Some(&wrap(5, &other)),
            held_long_enough
        ));
    }
    // HEALTH alone takes the turn gap until it has waited the bound.
    assert!(!mesh_write_bypasses_turn(&health, None, false));
    assert!(mesh_write_bypasses_turn(&health, None, true));
}
/// Station-side model of one Abort: RF takes a 200 ms turn, on air at the
/// station 30-115 ms into it; the station hears turn `k` when `heard(k)`
/// (from 45 to 100 ms into it). Returns the ms after the first ABORT write
/// of every copy the station sends: its heard-gap copies and the SDK's
/// 400 ms re-sends, each waiting for a heard gap (AbortCopies).
pub(super) fn abort_copy_times(
    heard: impl Fn(u64) -> bool,
    acked_after: u64,
) -> (Vec<u64>, Vec<u64>) {
    let mut bursts = AirBursts::default();
    let mut copies = AbortGapCopies::default();
    let mut sdk = AbortCopies::default();
    let first = 10_000u64;
    let id = 7u64;
    let mut sent = Vec::new();
    let mut gap_copy_times = Vec::new();
    let mut next_sdk = first + 400;
    let turns: Vec<u64> = (0..40).map(|k| 9_000 + 200 * k).collect();
    sdk.note_written(id);
    copies.note_written(id, b"abort", first);
    for now in 9_000..first + 6_000 {
        for (k, start) in turns.iter().enumerate() {
            if heard(k as u64) && now >= start + 45 && now <= start + 100 && (now - start) % 5 == 0
            {
                bursts.note_any(now);
                bursts.note_av_bay();
            }
        }
        if now < first {
            continue;
        }
        if now - first >= acked_after {
            copies.retire_unless(|_| false);
            break;
        }
        if now - first >= ABORT_GAP_COPY_WINDOW_MS {
            break;
        }
        let heard_gap = bursts.young_heard_gap(now, 30);
        if copies.take_due(now, heard_gap).is_some() {
            sent.push(now - first);
            gap_copy_times.push(now - first);
            continue;
        }
        if now >= next_sdk && !copies.copied_recently(id, now) {
            if !matches!(
                sdk.decide(id, now, true, heard_gap, |_| 0),
                AbortWrite::Hold
            ) {
                sent.push(now - first);
                sdk.note_written(id);
                next_sdk = now + 400;
            }
        }
    }
    for at in &sent {
        let abs = first + at;
        assert!(
            !turns
                .iter()
                .any(|start| abs >= start + 30 && abs <= start + 115),
            "a copy at +{at} ms lands on RF's air: {sent:?}"
        );
        // A gap copy waits for the gate's quiet time (30 ms): RF's burst can be
        // two air packets with a gap over S6 between them (sim radio-sched-sim
        // gapcopies-q30). The SDK's own re-send keeps its 0-20 ms jitter.
        if gap_copy_times.contains(at) {
            assert!(
                turns.iter().any(|start| abs >= start + 100 + 30
                    && abs <= start + 100 + MESH_CONTROL_GAP_WINDOW_MS),
                "a gap copy at +{at} ms before 30 ms of quiet air: {sent:?}"
            );
        }
    }
    let heard_gaps = turns
        .iter()
        .enumerate()
        .filter(|(k, _)| heard(*k as u64))
        .map(|(_, s)| s - first.min(*s))
        .collect();
    (sent, heard_gaps)
}
/// The young gap is measured from the AV bay's air (the stamp the turn gate
/// uses), the quiet time from any air: the RRLS's or the station's own write
/// opens no gap for an ABORT copy and delays one by its quiet time.
#[test]
fn an_abort_copy_gap_opens_on_av_bay_air_and_waits_for_quiet_air() {
    let mut bursts = AirBursts::default();
    bursts.note_any(1_000);
    assert!(
        !bursts.young_heard_gap(1_040, 30),
        "air that carried no AV-bay frame: no gap"
    );
    bursts.note_any(1_100);
    bursts.note_av_bay();
    assert!(!bursts.young_heard_gap(1_120, 30), "20 ms: not yet quiet");
    assert!(
        bursts.young_heard_gap(1_130, 30),
        "30 ms of quiet after the AV bay's air"
    );
    bursts.note_any(1_135); // the RRLS writes
    assert!(
        !bursts.young_heard_gap(1_150, 30),
        "quiet time restarts on any air"
    );
    assert!(
        !bursts.young_heard_gap(1_170, 30),
        "but the gap is 70 ms old: too late for a copy"
    );
}
/// While the Abort readback runs, a BOARD_RECOVERY_REQUEST is Abort-critical:
/// a re-send the command lane holds (a replayed contract waits for full
/// airtime and the modem's quiet boundary; T30: gate=control_capacity) is
/// admitted with the critical loan, but never outside the turn gap. Other
/// types, and the same type outside the readback, keep the command lane.
#[test]
fn an_abort_readback_query_takes_the_critical_loan_but_waits_for_the_gap() {
    crate::telemetry_schema::initialize().unwrap();
    let pack = |name: &str| {
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type(name),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                "GS",
                1,
                std::sync::Arc::from([0u8; 32]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let query = pack("BOARD_RECOVERY_REQUEST");
    set_abort_readback_active(false);
    assert!(
        !abort_readback_query(&query),
        "outside the Abort readback: the command lane"
    );
    set_abort_readback_active(true);
    assert!(abort_readback_query(&query));
    let other = serialize::pack_packet(
        &Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            1,
            std::sync::Arc::from([1u8]),
        )
        .unwrap(),
    )
    .to_vec();
    assert!(!abort_readback_query(&other), "only BOARD_RECOVERY_REQUEST");
    set_abort_readback_active(false);
    // The command lane's hold on a replayed contract, which the readback query skips.
    let wall = Instant::now();
    let mut cap = rfd_capacity::Capacity::new(64000, 35, 16);
    cap.committed_command_batch(wall, Some(35088), [55, 61], 116);
    assert!(cap.close_command_batch(wall, Some(35088), [11, 12]));
    cap.committed(wall, Some(35210), 47);
    cap.committed(wall, Some(35233), 59);
    cap.committed(wall, Some(35294), 150);
    cap.drained_virtual(35307021);
    assert!(
        !cap.ready_for_command(wall, Some(35344), 11, 84, true),
        "an ordinary re-send is held"
    );
    assert!(
        cap.ready_for(wall, Some(35344), true),
        "the Abort readback query goes"
    );
    // Taking turns: the gap still decides.
    let mut gated = rfd_capacity::Capacity::new(64000, 35, 16).with_turn_period(200);
    gated.enable_turn_gate();
    gated.note_air_rx((wall, Some(40_000)));
    assert!(
        !gated.ready_for(wall, Some(40_010), true),
        "RF's air was heard 10 ms ago: no gap yet"
    );
    assert!(gated.ready_for(wall, Some(40_040), true), "in the gap");
}
