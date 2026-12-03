use super::*;

const HZ: u32 = 1000;

/// An FC BOARD_HEALTH at FC uptime `uptime_ms` with the estimator words.
fn health(phase: u32, cycles: u32, start_ms: u32, uptime_ms: u64) -> [u32; 24] {
    let mut words = [0u32; 24];
    words[0] = 1;
    words[1] = 2 | 16 | 128;
    words[2] = uptime_ms as u32;
    words[3] = (uptime_ms >> 32) as u32;
    words[4] = HZ;
    words[13] = (TAG << 24) | (phase << 20) | (cycles & CYCLE_MASK);
    words[14] = 0x4F55 << 16;
    words[15] = word15(start_ms, 0);
    words
}

const FLIGHT: Context = Context {
    launched: true,
    expected: true,
};
const PAD: Context = Context {
    launched: false,
    expected: true,
};
const TEST_FIRE: Context = Context {
    launched: true,
    expected: false,
};

fn warnings(notices: &[Notice]) -> Vec<&str> {
    notices
        .iter()
        .filter_map(|n| match n {
            Notice::Warning(w) => Some(w.as_str()),
            _ => None,
        })
        .collect()
}
fn infos(notices: &[Notice]) -> Vec<&str> {
    notices
        .iter()
        .filter_map(|n| match n {
            Notice::Info(i) => Some(i.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn decodes_the_fc_words_and_nothing_else() {
    let report = decode(&health(2, 0x1005, 40_001, 40_251)).unwrap();
    assert_eq!(report.phase, Phase::Running);
    // Twelve cycle bits: bits 12..19 are the estimator status.
    assert_eq!(report.cycles, 0x005);
    // Word 15 carries the start in 16-tick units.
    assert_eq!(report.start_tick, Some(40_000));
    assert_eq!(report.since_start(), Some(Duration::from_millis(251)));
    assert_eq!(report.baro, None);
    let idle = decode(&health(0, 0, 0, 1_000)).unwrap();
    assert_eq!(
        (idle.phase, idle.start_tick, idle.since_start()),
        (Phase::Idle, None, None)
    );
    for (phase, expected) in [
        (1, Phase::Initializing),
        (3, Phase::Converged),
        (4, Phase::Paused),
        (5, Phase::Stopped),
        (6, Phase::Diverged),
    ] {
        assert_eq!(decode(&health(phase, 1, 1, 2)).unwrap().phase, expected);
    }
    // The start tick wraps with the 32-bit uptime word.
    let wrapped = decode(&health(2, 9, u32::MAX - 99, (1u64 << 32) + 100)).unwrap();
    assert_eq!(
        wrapped.since_start(),
        Some(Duration::from_millis(212)),
        "200 ms plus the 16-tick truncation"
    );
    // Older FC firmware (no tag), another board's generic word 13/15
    // counters (word 1 flags 4/64), an unknown phase, or a short report.
    let mut old = health(2, 5, 1, 2);
    old[13] = 0;
    old[15] = 0;
    assert_eq!(decode(&old), None);
    for flag in [4, 64] {
        let mut generic = health(2, 5, 1, 2);
        generic[1] |= flag;
        assert_eq!(decode(&generic), None, "flag {flag}");
    }
    assert_eq!(decode(&health(7, 5, 1, 2)), None);
    assert_eq!(decode(&health(2, 5, 1, 2)[..23]), None);
}

/// Launch accepted, the FC starts its filter 0.3 s later: one notification
/// with the start relative to Launch, and the status shows it running.
#[test]
fn the_start_after_launch_raises_one_notification_with_t_plus() {
    let tracker = Tracker::default();
    let t0 = Instant::now();
    assert!(
        tracker
            .observe(&health(0, 0, 0, 10_000), t0, Some(1_000_000), PAD)
            .is_empty()
    );
    assert_eq!(tracker.status(t0).state, "not_running");
    assert!(tracker.tick(t0 + Duration::from_secs(1), FLIGHT).is_empty());
    let launch = t0 + Duration::from_secs(1);
    // Initializing at once (no start yet), running 250 ms later.
    assert!(
        tracker
            .observe(
                &health(1, 0, 0, 11_050),
                launch + Duration::from_millis(60),
                Some(1_001_050),
                FLIGHT
            )
            .is_empty()
    );
    let notices = tracker.observe(
        &health(2, 12, 11_051, 11_301),
        launch + Duration::from_millis(550),
        Some(1_001_301),
        FLIGHT,
    );
    assert_eq!(
        infos(&notices),
        vec!["FC flight estimator running (Kalman filter started at T+0.3 s)"]
    );
    assert!(warnings(&notices).is_empty());
    // Its 1 s repeat and later reports do not repeat the notification.
    let notices = tracker.observe(
        &health(3, 62, 11_051, 12_301),
        launch + Duration::from_millis(1_550),
        Some(1_002_301),
        FLIGHT,
    );
    assert!(notices.is_empty(), "{notices:?}");
    assert!(
        tracker
            .tick(launch + Duration::from_secs(5), FLIGHT)
            .is_empty(),
        "started in time: no warning"
    );
    let status = tracker.status(launch + Duration::from_millis(2_550));
    assert_eq!(status.state, "running");
    assert_eq!(status.label, "FC estimator: running (converged)");
    assert_eq!(status.phase, Some(Phase::Converged));
    assert_eq!(status.rate_hz, Some(50.0));
    // The start tick 11_051 travels as 11_040 (16-tick units).
    assert_eq!(status.running_for_ms, Some(2_261));
    assert_eq!(status.started_t_plus_ms, Some(289));
    assert_eq!(
        status.started_network_ms,
        Some(1_001_040),
        "network stamp minus the time since start"
    );
    assert_eq!(status.report_age_ms, Some(1_000));
    assert!(status.launch_seen && status.expected && status.warning.is_none());
}

#[test]
fn a_start_seen_without_launch_says_how_long_ago() {
    let tracker = Tracker::default();
    let t0 = Instant::now();
    let notices = tracker.observe(&health(2, 600, 20_001, 32_001), t0, None, PAD);
    assert_eq!(
        infos(&notices),
        vec!["FC flight estimator running (Kalman filter started 12.0 s ago)"]
    );
    assert_eq!(
        tracker.status(t0).started_network_ms,
        None,
        "no SEDSnet stamp"
    );
}

/// Launch accepted and no running report within the timeout: one warning,
/// naming what the FC last said; a later start still notifies.
#[test]
fn no_start_within_the_timeout_warns_once() {
    let tracker = Tracker::default();
    let launch = Instant::now();
    assert!(tracker.tick(launch, FLIGHT).is_empty());
    assert!(
        tracker
            .tick(launch + START_TIMEOUT - Duration::from_millis(1), FLIGHT)
            .is_empty()
    );
    let notices = tracker.tick(launch + START_TIMEOUT, FLIGHT);
    assert_eq!(
        warnings(&notices),
        vec![
            "FC flight estimator not running: Launch was accepted 3.0 s ago and no FC report has said its Kalman filter is running."
        ]
    );
    assert!(
        tracker
            .tick(launch + Duration::from_secs(4), FLIGHT)
            .is_empty(),
        "once"
    );
    let status = tracker.status(launch + Duration::from_secs(4));
    assert_eq!(status.state, "not_running");
    assert_eq!(
        status.warning.as_deref(),
        Some("FC flight estimator not running 4.0 s after Launch.")
    );
    // It starts late: the notification still comes, and the warning clears.
    let notices = tracker.observe(
        &health(2, 3, 5_001, 5_101),
        launch + Duration::from_millis(4_200),
        None,
        FLIGHT,
    );
    assert_eq!(
        infos(&notices),
        vec!["FC flight estimator running (Kalman filter started at T+4.1 s)"]
    );
    assert_eq!(
        tracker
            .status(launch + Duration::from_millis(4_300))
            .warning,
        None
    );

    // A new flight: back on the pad clears Launch; stuck initializing this time.
    let tracker = Tracker::default();
    tracker.tick(launch, FLIGHT);
    tracker.observe(
        &health(1, 0, 0, 1_000),
        launch + Duration::from_millis(100),
        None,
        FLIGHT,
    );
    let notices = tracker.tick(launch + Duration::from_secs(3), FLIGHT);
    assert_eq!(
        warnings(&notices),
        vec![
            "FC flight estimator not running: Launch was accepted 3.0 s ago and it reports its Kalman filter initializing."
        ]
    );
    assert!(
        tracker
            .tick(launch + Duration::from_secs(4), PAD)
            .is_empty()
    );
    assert!(!tracker.status(launch + Duration::from_secs(4)).launch_seen);
    assert!(
        tracker
            .tick(launch + Duration::from_secs(5), FLIGHT)
            .is_empty(),
        "a fresh Launch restarts the timeout"
    );
    assert_eq!(
        warnings(&tracker.tick(launch + Duration::from_secs(8), FLIGHT)).len(),
        1
    );
}

#[test]
fn stopped_or_diverged_after_launch_warns_once_each() {
    let tracker = Tracker::default();
    let t = Instant::now();
    tracker.tick(t, FLIGHT);
    tracker.observe(&health(2, 10, 1_001, 1_201), t, None, FLIGHT);
    let notices = tracker.observe(
        &health(6, 300, 1_001, 7_201),
        t + Duration::from_secs(6),
        None,
        FLIGHT,
    );
    assert_eq!(warnings(&notices).len(), 1);
    assert!(
        warnings(&notices)[0].starts_with("FC flight estimator diverged:"),
        "{notices:?}"
    );
    assert!(
        tracker
            .observe(
                &health(6, 550, 1_001, 12_201),
                t + Duration::from_secs(11),
                None,
                FLIGHT
            )
            .is_empty(),
        "no repeat"
    );
    let status = tracker.status(t + Duration::from_secs(11));
    assert_eq!(
        (status.state, status.label.as_str()),
        ("faulted", "FC estimator: faulted (diverged)")
    );
    assert!(
        status
            .warning
            .unwrap()
            .starts_with("FC flight estimator diverged:")
    );
    // A break-up abort: stopped, then the sensor restart's Launch runs it again.
    let notices = tracker.observe(
        &health(5, 560, 1_001, 13_201),
        t + Duration::from_secs(12),
        None,
        FLIGHT,
    );
    assert_eq!(
        warnings(&notices),
        vec![
            "FC flight estimator stopped: the FC's Kalman filter is no longer running (a break-up abort or a sensor restart)."
        ]
    );
    let notices = tracker.observe(
        &health(2, 570, 13_501, 13_701),
        t + Duration::from_secs(13),
        None,
        FLIGHT,
    );
    assert_eq!(
        infos(&notices),
        vec!["FC flight estimator running (Kalman filter started at T+12.8 s)"]
    );
    assert_eq!(tracker.status(t + Duration::from_secs(13)).state, "running");
}

#[test]
fn a_stop_on_the_pad_is_not_a_flight_fault() {
    let tracker = Tracker::default();
    let t = Instant::now();
    assert!(
        tracker
            .observe(&health(5, 0, 0, 1_000), t, None, PAD)
            .is_empty()
    );
    // Divergence is always worth a warning when an FC is expected.
    assert_eq!(
        warnings(&tracker.observe(&health(6, 9, 500, 1_500), t, None, PAD)).len(),
        1
    );
}

#[test]
fn a_cycle_counter_that_stops_is_a_stall() {
    let tracker = Tracker::default();
    let t = Instant::now();
    tracker.tick(t, FLIGHT);
    tracker.observe(&health(3, 0xF_FFF0, 1_001, 10_001), t, None, FLIGHT);
    // Wraps at 20 bits and still advancing.
    assert!(
        tracker
            .observe(
                &health(3, 0x0_0010, 1_001, 10_641),
                t + Duration::from_millis(640),
                None,
                FLIGHT
            )
            .is_empty()
    );
    assert_eq!(
        tracker.status(t + Duration::from_millis(640)).rate_hz,
        Some(50.0)
    );
    let notices = tracker.observe(
        &health(3, 0x0_0010, 1_001, 15_641),
        t + Duration::from_millis(5_640),
        None,
        FLIGHT,
    );
    assert_eq!(
        warnings(&notices),
        vec![
            "FC flight estimator stalled: its Kalman filter cycle count has not advanced in 5.0 s."
        ]
    );
    let status = tracker.status(t + Duration::from_millis(5_640));
    assert_eq!(
        (status.state, status.label.as_str(), status.stalled),
        ("faulted", "FC estimator: faulted (stalled)", true)
    );
    assert_eq!(status.rate_hz, Some(0.0));
    assert!(
        tracker
            .observe(
                &health(3, 0x0_0010, 1_001, 20_641),
                t + Duration::from_millis(10_640),
                None,
                FLIGHT
            )
            .is_empty(),
        "once"
    );
    let notices = tracker.observe(
        &health(3, 0x0_0100, 1_001, 25_641),
        t + Duration::from_millis(15_640),
        None,
        FLIGHT,
    );
    assert_eq!(infos(&notices), vec!["FC flight estimator cycling again."]);
    assert_eq!(
        tracker.status(t + Duration::from_millis(15_640)).state,
        "running"
    );
    // A paused filter does not cycle and is not a stall.
    tracker.observe(
        &health(4, 0x0_0100, 1_001, 30_641),
        t + Duration::from_secs(20),
        None,
        FLIGHT,
    );
    assert!(
        tracker
            .observe(
                &health(4, 0x0_0100, 1_001, 35_641),
                t + Duration::from_secs(25),
                None,
                FLIGHT
            )
            .is_empty()
    );
    assert_eq!(
        tracker.status(t + Duration::from_secs(25)).state,
        "not_running"
    );
}

/// A test fire has no FC: nothing warns, whatever is (or is not) reported.
#[test]
fn a_test_fire_without_an_fc_never_warns() {
    let tracker = Tracker::default();
    let t = Instant::now();
    for s in 0..10 {
        assert!(
            tracker
                .tick(t + Duration::from_secs(s), TEST_FIRE)
                .is_empty()
        );
    }
    let status = tracker.status(t + Duration::from_secs(10));
    assert_eq!((status.state, status.warning), ("not_expected", None));
    assert_eq!(status.label, "FC estimator: no FC in this configuration");
    for (phase, cycles, at) in [(2, 5, 1_000), (2, 5, 6_000), (6, 5, 7_000), (5, 5, 8_000)] {
        let notices = tracker.observe(
            &health(phase, cycles, 500, at),
            t + Duration::from_millis(at),
            None,
            TEST_FIRE,
        );
        assert!(warnings(&notices).is_empty(), "{notices:?}");
    }
}

#[test]
fn publishes_changes_at_once_and_ages_once_a_second() {
    let tracker = Tracker::default();
    let mut rx = tracker.subscribe();
    let t = Instant::now();
    tracker.tick(t, FLIGHT);
    assert_eq!(
        tracker.publish(t).map(|s| s.state),
        Some("not_running"),
        "news is recorded"
    );
    assert!(rx.has_changed().unwrap());
    rx.borrow_and_update();
    assert_eq!(tracker.publish(t + Duration::from_millis(250)), None);
    assert!(!rx.has_changed().unwrap(), "nothing new within a second");
    tracker.observe(
        &health(2, 3, 1_001, 1_101),
        t + Duration::from_millis(300),
        None,
        FLIGHT,
    );
    let news = tracker.publish(t + Duration::from_millis(300)).unwrap();
    assert_eq!(news.state, "running");
    assert_eq!(rx.borrow_and_update().state, "running");
    assert_eq!(
        tracker.publish(t + Duration::from_millis(1_400)),
        None,
        "an age alone is not recorded"
    );
    assert!(
        rx.has_changed().unwrap(),
        "but the time since start is republished"
    );
    assert_eq!(
        rx.borrow_and_update().running_for_ms,
        Some(1_209),
        "start 1_001 travels as 992"
    );
    let json = serde_json::to_value(tracker.snapshot()).unwrap();
    assert_eq!(json["state"], "running");
    assert_eq!(json["phase"], "running");
    assert_eq!(json["label"], "FC estimator: running");
}

/// The barometer ground reference: mode and shift since boot in word 15
/// bits 18..31, the pressure from the FC's own BAROMETER_DATA (alt, prs, tmp).
#[test]
fn shows_the_barometer_ground_reference() {
    let with_baro = |mode: u32, shift: i32, start: u32| {
        let mut words = health(if start == 0 { 0 } else { 2 }, 5, start, 40_251);
        words[15] = word15(start, (((shift as u32) & 0xFFF) << 2) | mode);
        words
    };
    let report = decode(&with_baro(1, 180, 0)).unwrap();
    assert_eq!(
        report.baro,
        Some(BaroRef {
            mode: BaroMode::Tracking,
            shift_pa: 180
        })
    );
    assert_eq!(
        report.start_tick, None,
        "the reference bits are not a start"
    );
    let report = decode(&with_baro(3, -2047, 40_001)).unwrap();
    assert_eq!(
        report.baro,
        Some(BaroRef {
            mode: BaroMode::Frozen,
            shift_pa: -2047
        })
    );
    assert_eq!(
        (report.start_tick, report.since_start()),
        (Some(40_000), Some(Duration::from_millis(251)))
    );
    assert_eq!(
        decode(&with_baro(0, 0, 0)).unwrap().baro,
        None,
        "no reference yet"
    );

    // The FC's altitude is measured from the pressure that maps it to 0 m:
    // ISA pressure altitude of the sample minus that of the reference.
    let isa_alt = |p: f64| 44_330.77 * (1.0 - (p / 101_325.0).powf(0.190_263));
    let isa_prs = |h: f64| 101_325.0 * (1.0 - h / 44_330.77).powf(1.0 / 0.190_263);
    let reference = 100_320.0f64;
    let pressure = |alt: f64| isa_prs(isa_alt(reference) + alt);
    for alt in [0.0, 12.5, -3.0, 2_900.0] {
        let got = reference_pressure(&[alt as f32, pressure(alt) as f32, 21.0]).unwrap();
        assert!((got - reference).abs() < 2.0, "{alt} m: {got}");
    }
    // A high pad (the 890 m site): the old sea-level form would be about 2% off.
    let high = isa_prs(890.0);
    for alt in [0.0, 457.2, 3_047.5] {
        let got = reference_pressure(&[alt as f32, isa_prs(890.0 + alt) as f32, 21.0]).unwrap();
        assert!(
            (got - high).abs() < 2.0,
            "890 m pad, {alt} m: {got} vs {high}"
        );
    }
    assert_eq!(
        reference_pressure(&[0.0, 20.0, 100_000.0]),
        None,
        "not (alt, prs, tmp)"
    );
    assert_eq!(reference_pressure(&[1.0]), None);

    let tracker = Tracker::default();
    let t = Instant::now();
    tracker.observe_barometer(&[1.5, pressure(1.5) as f32, 20.0], t);
    tracker.observe(&with_baro(1, 180, 0), t, None, PAD);
    let status = tracker.status(t);
    assert_eq!(status.baro_mode, Some(BaroMode::Tracking));
    assert_eq!(status.baro_ref_hpa, Some(1003.2));
    assert_eq!(status.baro_drift_hpa, Some(1.8));
    assert_eq!(
        status.baro_label.as_deref(),
        Some("Baro ref 1003.2 hPa · drift +1.8 hPa · tracking")
    );
    tracker.publish(t);
    // Handling the vehicle pauses it; Launch freezes it: both are news.
    tracker.observe(&with_baro(2, 180, 0), t, None, PAD);
    assert_eq!(
        tracker
            .publish(t + Duration::from_millis(10))
            .and_then(|s| s.baro_label),
        Some("Baro ref 1003.2 hPa · drift +1.8 hPa · paused (not still)".into())
    );
    tracker.observe(&with_baro(3, 2047, 40_001), t, None, FLIGHT);
    assert_eq!(
        tracker
            .publish(t + Duration::from_millis(20))
            .and_then(|s| s.baro_label),
        Some("Baro ref 1003.2 hPa · drift beyond +20.5 hPa · frozen".into())
    );
    // Stale reports show nothing.
    let later = t + REPORT_FRESH + Duration::from_secs(1);
    let status = tracker.status(later);
    assert_eq!(
        (status.baro_mode, status.baro_ref_hpa, status.baro_label),
        (None, None, None)
    );
}

/// `health` with the estimator status byte (mode, origin, FC flight state).
fn health_with_status(mode: u32, origin: u32, fc_state: u32, uptime_ms: u64) -> [u32; 24] {
    let mut words = health(
        if mode == 2 { 2 } else { 0 },
        7,
        if mode == 2 { 1 } else { 0 },
        uptime_ms,
    );
    words[13] |= (mode | (origin << 2) | (fc_state << 4)) << 12;
    words
}

#[test]
fn decodes_the_estimator_status() {
    let running = decode(&health_with_status(2, 3, 4, 10_000)).unwrap();
    assert_eq!(
        (
            running.mode,
            running.origin,
            running.fc_state,
            running.cycles
        ),
        (Mode::Running, Some(Origin::FcItself), Some(4), 7)
    );
    let station = decode(&health_with_status(2, 1, 5, 10_000)).unwrap();
    assert_eq!(station.origin, Some(Origin::StationLaunch));
    assert_eq!(
        decode(&health_with_status(2, 2, 3, 10_000)).unwrap().origin,
        Some(Origin::OperatorStart)
    );
    let armed = decode(&health_with_status(1, 0, 2, 10_000)).unwrap();
    assert_eq!(
        (armed.mode, armed.origin, armed.fc_state),
        (Mode::Armed, None, Some(2))
    );
    assert_eq!(
        decode(&health_with_status(3, 0, 2, 10_000)).unwrap().mode,
        Mode::Stopped
    );
    assert_eq!(
        decode(&health_with_status(0, 0, 0, 10_000)).unwrap().mode,
        Mode::Disabled
    );
    // An FC flight state beyond Recovery is not shown.
    assert_eq!(
        decode(&health_with_status(1, 0, 15, 10_000))
            .unwrap()
            .fc_state,
        None
    );
}

#[test]
fn the_kalman_health_line_says_disabled_armed_or_running_and_goes_stale() {
    let tracker = Tracker::default();
    let t0 = Instant::now();
    assert_eq!(health_line(&tracker.status(t0)).badge, "Unknown");
    tracker.observe(&health_with_status(1, 0, 2, 10_000), t0, None, PAD);
    let line = health_line(&tracker.status(t0));
    assert_eq!(
        (line.key.as_str(), line.badge.as_str(), line.tone.as_str()),
        ("kalman", "Armed", "healthy")
    );
    assert!(
        line.value.starts_with("Armed: starts at Launch"),
        "{}",
        line.value
    );
    // A false detection: running in Ascent, started by the FC itself.
    tracker.observe(
        &health_with_status(2, 3, 4, 15_000),
        t0 + Duration::from_secs(5),
        None,
        PAD,
    );
    let status = tracker.status(t0 + Duration::from_secs(5));
    assert_eq!(
        (
            status.filter,
            status.filter_flight_state,
            status.filter_origin
        ),
        (Some(Mode::Running), Some("Ascent"), Some(Origin::FcItself))
    );
    let line = health_line(&status);
    assert_eq!(line.badge, "Running");
    assert!(
        line.value.contains("Ascent") && line.value.contains("FC itself, no station Launch"),
        "{}",
        line.value
    );
    // Kalman stop: disabled (stopped), back in Armed; no origin.
    tracker.observe(
        &health_with_status(3, 0, 2, 20_000),
        t0 + Duration::from_secs(10),
        None,
        PAD,
    );
    let status = tracker.status(t0 + Duration::from_secs(10));
    assert_eq!(
        (status.filter, status.filter_origin),
        (Some(Mode::Stopped), None)
    );
    let line = health_line(&status);
    assert_eq!(
        (line.badge.as_str(), line.tone.as_str()),
        ("Disabled", "warning")
    );
    // A station Launch run says so.
    tracker.observe(
        &health_with_status(2, 1, 3, 25_000),
        t0 + Duration::from_secs(15),
        None,
        FLIGHT,
    );
    assert!(
        health_line(&tracker.status(t0 + Duration::from_secs(15)))
            .value
            .contains("station Launch")
    );
    // No fresh report: unknown, never the last value.
    let stale =
        tracker.status(t0 + Duration::from_secs(15) + REPORT_FRESH + Duration::from_millis(1));
    assert_eq!(stale.filter, None);
    let line = health_line(&stale);
    assert_eq!(
        (line.badge.as_str(), line.tone.as_str()),
        ("Unknown", "stale")
    );
}

#[tokio::test]
async fn the_fc_card_in_network_health_carries_sd_and_kalman_lines() {
    let state = crate::state::tests::test_app_state().await;
    let mut rows = vec![
        crate::types::NetworkBoardHealthEntry {
            sender_id: "DAQ".into(),
            ..Default::default()
        },
        crate::types::NetworkBoardHealthEntry {
            sender_id: crate::types::Board::FlightComputer.sender_id().into(),
            ..Default::default()
        },
    ];
    project_network_health(&state, &mut rows);
    assert!(rows[0].health_lines.is_empty(), "only the FC card");
    let keys: Vec<_> = rows[1]
        .health_lines
        .iter()
        .map(|l| (l.key.as_str(), l.badge.as_str()))
        .collect();
    assert_eq!(
        keys,
        [("sd", "Unknown"), ("kalman", "Unknown")],
        "no fresh FC report yet"
    );
    state.fc_estimator.observe(
        &health_with_status(2, 3, 4, 10_000),
        Instant::now(),
        None,
        PAD,
    );
    project_network_health(&state, &mut rows);
    assert_eq!(rows[1].health_lines.len(), 2, "replaced, not appended");
    assert_eq!(rows[1].health_lines[1].badge, "Running");
    // Served in the network topology frame's health rows.
    let json = serde_json::to_value(&rows[1]).unwrap();
    assert_eq!(json["health_lines"][1]["key"], "kalman");
    assert!(
        serde_json::to_value(&rows[0])
            .unwrap()
            .get("health_lines")
            .is_none()
    );
}
