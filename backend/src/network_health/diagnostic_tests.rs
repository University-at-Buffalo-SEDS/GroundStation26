use super::*;
fn at(t: Instant, ms: u64) -> Instant {
    t + std::time::Duration::from_millis(ms)
}
#[test]
fn exact_uptime_optional_capabilities_and_invalid_versions() {
    let mut words = [0; 24];
    words[0] = 1;
    words[2] = u32::MAX;
    words[3] = 7;
    words[4] = 1000;
    words[7] = 123;
    let report = decode_diagnostics(&words).unwrap();
    assert_eq!(report.uptime_ticks, (7u64 << 32) | u64::from(u32::MAX));
    assert_eq!(report.heap_live_bytes, None);
    assert_eq!(report.can_rx_drops, None);
    words[1] = 1 | 2 | 16;
    let report = decode_diagnostics(&words).unwrap();
    assert_eq!(report.heap_live_bytes, Some(123));
    assert_eq!(report.can_rx_drops, Some(0));
    assert_eq!(report.sd_flushed_records, Some(0));
    words[0] = 2;
    assert!(decode_diagnostics(&words).is_none());
    words[0] = 1;
    words[4] = 0;
    assert!(decode_diagnostics(&words).is_none());
    assert!(decode_diagnostics(&[]).is_none());
}
#[test]
fn diagnostics_age_separately_and_do_not_fake_traffic_or_hide_modes() {
    let mut tracker = Tracker::default();
    let at = Instant::now();
    tracker.observe("FC", at, 1000);
    let mut words = [0; 24];
    words[0] = 1;
    words[2] = 1234;
    words[4] = 1000;
    assert!(tracker.observe_diagnostics("FC", &words, at, 1000));
    let rows = tracker.snapshot(at + std::time::Duration::from_secs(16), false);
    assert!(!rows[0].healthy);
    assert_eq!(rows[0].diagnostics.as_ref().unwrap().received_age_ms, 16000);
    assert!(tracker.snapshot(at, true).is_empty());
}
#[test]
fn launch_log_companion_requires_daq_and_ages_independently_of_all_other_health() {
    let mut tracker = Tracker::default();
    let now = Instant::now();
    let mut base = [0; 24];
    base[0] = 1;
    base[4] = 1000;
    let launch = [42, 0, 20_000, 0, 10, 0, 7];
    let expected = Some(([42, 20_000], 10));
    assert!(!tracker.observe_launch_log_status("FC", &launch, now, 1000, 0, 0));
    assert!(!tracker.observe_launch_log_status("@123", &launch, now, 1000, 0, 0));
    assert!(tracker.observe_diagnostics("DAQ", &base, now, 1000));
    assert!(tracker.observe_launch_log_status("DAQB", &launch, at(now, 100), 1100, 0, 0));
    let projected = |tracker: &mut Tracker, time, expected| {
        tracker
            .snapshot_with_launch_expected(time, false, expected, true)
            .remove(0)
            .diagnostics
            .unwrap()
            .launch_log
            .unwrap()
    };
    let initial = projected(&mut tracker, at(now, 500), expected);
    assert_eq!(initial.received_age_ms, 400);
    assert_eq!(initial.matches_expected, Some(true));
    assert_eq!(
        initial.flags & (16 | 32),
        0,
        "matching clock is not evidence of open files"
    );
    assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 1000), 2000));
    assert!(tracker.observe_sd_status("DAQ", &[3, 0, 0, 0, 0, 0, 0, 0], at(now, 1200), 2200));
    let stale = projected(&mut tracker, at(now, 13_000), expected);
    assert_eq!(stale.received_age_ms, 12_900);
    assert_eq!(stale.session, 42);
    assert!(!tracker.observe_launch_log_status("DAQ", &[0; 6], at(now, 14_000), 15_000, 0, 0));
    assert_eq!(
        projected(&mut tracker, at(now, 14_000), Some(([0, 0], 11))).matches_expected,
        Some(false)
    );
    let reset = [0, 0, 0, 0, 11, 0, 1];
    assert!(tracker.observe_launch_log_status("DAQ", &reset, at(now, 15_000), 16_000, 0, 0));
    let accepted_reset = projected(&mut tracker, at(now, 15_100), Some(([0, 0], 11)));
    assert_eq!(accepted_reset.received_age_ms, 100);
    assert_eq!(accepted_reset.matches_expected, Some(true));
    assert_eq!(accepted_reset.session, 0);
    let utc = 1_798_000_000_000;
    assert!(tracker.observe_launch_log_status(
        "DAQ",
        &reset,
        at(now, 16_000),
        17_000,
        utc - 30_000,
        utc
    ));
    let delayed = projected(&mut tracker, at(now, 16_500), Some(([0, 0], 11)));
    assert_eq!(delayed.received_age_ms, 30_500);
    assert_eq!(
        delayed.matches_expected,
        Some(true),
        "exact match never hides transport age"
    );
    assert!(!tracker.observe_launch_log_status(
        "DAQ",
        &launch,
        at(now, 17_000),
        18_000,
        utc + 101,
        utc
    ));
    assert_eq!(
        projected(&mut tracker, at(now, 17_000), Some(([0, 0], 11))).received_age_ms,
        31_000
    );
    tracker.clear();
    assert!(
        tracker
            .snapshot_with_launch_expected(at(now, 16_000), false, expected, true)
            .is_empty()
    );
}
#[test]
fn sd_companion_has_independent_freshness_and_cannot_replace_base_health() {
    let mut tracker = Tracker::default();
    let now = Instant::now();
    let mut base = [0; 24];
    base[0] = 1;
    base[4] = 1000;
    base[2] = 123;
    assert!(tracker.observe_diagnostics("DAQ", &base, now, 1000));
    let sd = [3, u32::MAX, 10, 5, 2, 42, 41, 1];
    assert!(!tracker.observe_sd_status("FC", &sd, now, 1000));
    assert!(tracker.observe_sd_status("DAQ", &sd, at(now, 100), 1100));
    let row = tracker.snapshot(at(now, 500), false).remove(0);
    let report = row.diagnostics.unwrap();
    assert_eq!(report.version, 1);
    assert_eq!(report.uptime_ticks, 123);
    assert_eq!(report.received_age_ms, 500);
    assert_eq!(report.sd_status_received_age_ms, Some(400));
    assert_eq!(report.sd_last_write_age_ms, None);
    assert_eq!(report.sd_last_flush_age_ms, Some(10));
    assert_eq!(
        row.rx_observations, 0,
        "diagnostics do not fabricate ordinary traffic"
    );
    base[2] = 456;
    assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 900), 1900));
    let report = tracker
        .snapshot(at(now, 1000), false)
        .remove(0)
        .diagnostics
        .unwrap();
    assert_eq!(report.uptime_ticks, 456);
    assert_eq!(report.received_age_ms, 100);
    assert_eq!(report.sd_status_received_age_ms, Some(900));
    assert_eq!(report.sd_retry_requested_token, Some(42));
    assert!(!tracker.observe_sd_status("DAQ", &[0; 7], at(now, 1100), 2100));
    assert_eq!(tracker.daq_sd_status(at(now, 13_000)).unwrap().1, 12_900);
    assert!(
        decode_diagnostics(&[0; 32]).is_none(),
        "BOARD_HEALTH remains exactly24 words/version1"
    );
}

#[test]
fn daq_recording_status_is_published_before_and_without_a_board_health_report() {
    let now = Instant::now();
    let mut tracker = Tracker::default();
    tracker.observe("DAQ", now, 1000);
    assert!(tracker.observe_sd_status("DAQ", &[7, 0, 0, 0, 0, 0, 0, 0], at(now, 100), 1100));
    let rows = tracker.snapshot(at(now, 200), false);
    let report = rows[0]
        .diagnostics
        .as_ref()
        .expect("SD status reaches the operator without BOARD_HEALTH");
    assert_eq!(
        report.version, 0,
        "version 0 marks a report without board health"
    );
    assert_eq!(report.sd_flags, Some(7));
    assert_eq!(report.sd_status_received_age_ms, Some(100));
    assert!(
        tracker.recording_snapshot(at(now, 200))[0]
            .diagnostics
            .is_none(),
        "recordings never store a board health report the board did not send"
    );
    let mut base = [0_u32; 24];
    base[0] = 1;
    base[4] = 1000;
    assert!(tracker.observe_diagnostics("DAQ", &base, at(now, 300), 1300));
    let report = tracker.snapshot(at(now, 400), false)[0]
        .diagnostics
        .clone()
        .unwrap();
    assert_eq!(report.version, 1);
    assert_eq!(report.sd_flags, Some(7));
}
