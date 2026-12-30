use super::*;
use std::time::Duration;
fn at(t: Instant, ms: u64) -> Instant {
    t + Duration::from_millis(ms)
}
/// A silent board is shown offline after a timeout set by its link, not a flat 12 s (fullnet: a hung FC
/// read healthy for 12 s). Umbilical (CAN) boards: 3 s; radio boards: 6 s, above the longest frame gap seen
/// at 30% radio loss (RF 4.3 s, PB 2.8 s, FC 1.3 s); a board whose link is not known yet keeps 12 s.
#[test]
fn chamber_check_is_listed_only_while_a_chamber_pt_is_installed() {
    let t = Instant::now();
    // Chamber no-signal active, CH6 at 0.012 V (the 2026-11-16 fire, no PT on P4).
    let words: [u32; 10] = [
        1 | 0x200,
        0x80 | (0x80 << 16),
        0,
        0,
        0,
        1 << 16,
        14_180 | (14_200 << 16),
        8 | (12 << 16),
        0xFFFF_FFFF,
        12_500 | (50 << 16),
    ];
    let mut tracker = Tracker::default();
    assert!(
        tracker
            .observe_input_health("DAQ", &words, t, 100_000)
            .is_some()
    );
    let input = |tracker: &mut Tracker| {
        tracker
            .snapshot(t, false)
            .into_iter()
            .find(|row| row.sender_id == "DAQ")
            .unwrap()
            .diagnostics
            .unwrap()
            .daq_input
            .unwrap()
    };
    let installed = input(&mut tracker);
    assert!(installed.chamber_pt_installed, "installed by default");
    assert!(
        installed
            .faults
            .iter()
            .any(|f| f.key == "chamber_no_signal" && f.active)
    );
    tracker.set_chamber_pt_installed(false);
    let absent = input(&mut tracker);
    assert!(!absent.chamber_pt_installed);
    assert!(absent.faults.iter().all(|f| f.key != "chamber_no_signal"));
    assert_eq!(absent.chamber_mv, Some(12));
}
#[test]
fn a_silent_board_goes_offline_after_its_link_timeout() {
    let t = Instant::now();
    let mut tracker = Tracker::default();
    for b in ["VB", "FC", "XX"] {
        tracker.observe(b, t, 100_000);
    }
    tracker.membership("VB", "umbilical_comms");
    tracker.membership("FC", "rocket_comms");
    let healthy = |tracker: &mut Tracker, b: &str, ms| {
        tracker
            .snapshot(at(t, ms), false)
            .into_iter()
            .find(|row| row.sender_id == b)
            .map(|row| row.healthy)
            .unwrap()
    };
    assert!(tracker.connected_for("FC", at(t, 5_900)).is_some());
    assert!(healthy(&mut tracker, "VB", 4_900));
    assert!(!healthy(&mut tracker, "VB", 5_100));
    assert!(healthy(&mut tracker, "FC", 5_900));
    assert!(!healthy(&mut tracker, "FC", 6_100));
    assert!(healthy(&mut tracker, "XX", 11_900));
    assert!(!healthy(&mut tracker, "XX", 12_100));
    assert!(tracker.connected_for("VB", at(t, 5_100)).is_none());
}
#[test]
fn clock_offset_ignores_transport_delay_within_its_window() {
    let t = Instant::now();
    let mut tracker = Tracker::default();
    let offset = |tracker: &mut Tracker, now| {
        tracker
            .snapshot(now, false)
            .into_iter()
            .find(|row| row.sender_id == "RF")
            .and_then(|row| row.clock_offset_ms)
    };
    // A packet that arrives promptly shows the real 20 ms offset; one that
    // sat 30 s in a radio queue does not replace it.
    tracker.observe("RF", t, 100_000);
    tracker.observe_clock("RF", 100_020, 100_000, t);
    tracker.observe("RF", at(t, 2_000), 102_000);
    tracker.observe_clock("RF", 102_000 - 30_000, 102_000, at(t, 2_000));
    assert_eq!(offset(&mut tracker, at(t, 2_000)), Some(20));
    // Once the prompt sample ages out, the newest sample is the estimate,
    // so a clock that really is behind still shows.
    tracker.observe("RF", at(t, 11_000), 111_000);
    tracker.observe_clock("RF", 111_000 - 30_000, 111_000, at(t, 11_000));
    assert_eq!(offset(&mut tracker, at(t, 11_000)), Some(-30_000));
}
#[test]
fn rf_tx_timing_block_is_tagged_and_never_shadows_sd_or_adc_words() {
    let mut words = [0_u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[1] = 1 | 2 | 8;
    assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None); // older RF
    words[16..22].copy_from_slice(&[0x3154_4652, 7, 90, 2400, 11, 3]);
    let decoded = decode_diagnostics(&words).unwrap();
    assert_eq!(
        decoded.rf_tx_timing,
        Some(RfTxTiming {
            ack_frames: 7,
            ack_mean_ms: 90,
            ack_max_ms: 2400,
            queue_high_water: 11,
            stale_drops: 3,
        })
    );
    assert_eq!(decoded.sd_accepted_records, None);
    assert_eq!(decoded.sd_max_write_ms, None);
    assert_eq!(decoded.adc_overruns, None);
    for flag in [16, 32, 128] {
        words[1] = 1 | flag;
        assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None);
    }
    words[1] = 1;
    words[16] = 0x3154_4653;
    assert_eq!(decode_diagnostics(&words).unwrap().rf_tx_timing, None);
}
#[test]
fn gb_power_monitor_block_is_tagged_and_never_shadows_sd_words() {
    let mut words = [0_u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[1] = 1 | 4 | 8 | 64;
    assert_eq!(decode_diagnostics(&words).unwrap().power_monitors, None); // older GB
    words[16..22].copy_from_slice(&[0x3143_544C, 1, 4000, 9, 2, 1]);
    let decoded = decode_diagnostics(&words).unwrap();
    assert_eq!(
        decoded.power_monitors,
        Some(PowerMonitorHealth {
            voltage_present: true,
            current_present: false,
            retry_delay_ms: 4000,
            retries: 9,
            bus_clears: Some(2),
            failed_bus_clears: Some(1),
        })
    );
    assert_eq!(decoded.rf_tx_timing, None);
    assert_eq!(decoded.current_sense, None);
    for flag in [16, 32, 128] {
        words[1] = 1 | flag;
        assert_eq!(decode_diagnostics(&words).unwrap().power_monitors, None);
    }
    let json = serde_json::to_value(
        decode_diagnostics(&[
            1, 0, 0, 0, 1000, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap(),
    )
    .unwrap();
    assert!(json.get("power_monitors").is_none() && json.get("current_sense").is_none());
}
#[test]
fn pb_power_monitor_block_has_no_bus_clear_counters() {
    let mut words = [0_u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[1] = 1;
    words[16..20].copy_from_slice(&[0x3143_544C, 2, 8000, 5]);
    let mut tracker = Tracker::default();
    let now = Instant::now();
    assert!(tracker.observe_diagnostics("PB", &words, now, 1));
    assert!(tracker.observe_diagnostics("GB", &words, now, 1));
    let power = |sender: &str| {
        tracker.boards[sender]
            .diagnostics
            .as_ref()
            .unwrap()
            .0
            .power_monitors
            .clone()
            .unwrap()
    };
    assert_eq!(
        power("PB"),
        PowerMonitorHealth {
            voltage_present: false,
            current_present: true,
            retry_delay_ms: 8000,
            retries: 5,
            bus_clears: None,
            failed_bus_clears: None,
        }
    );
    assert_eq!(power("GB").bus_clears, Some(0));
}
#[test]
fn ab_current_sense_status_names_channels_and_flags() {
    let mut words = [0_u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[1] = 1 | 4 | 64;
    words[16] = 0x3146_4552; // AB refusal block in 16..18 is not ours
    assert_eq!(decode_diagnostics(&words).unwrap().current_sense, None); // older AB
    words[19] = 0x314E_5343;
    words[20] = 0xF | (1 << 8) | (0b101 << 16);
    let status = decode_diagnostics(&words).unwrap().current_sense.unwrap();
    assert_eq!(status.untrusted, ["N2O", "N2", "Igniter", "H-bridge"]);
    assert!(status.mismatch_abort_enabled);
    assert_eq!(status.mismatch_latched, ["N2O", "Igniter"]);
    words[20] = 0b0100;
    let status = decode_diagnostics(&words).unwrap().current_sense.unwrap();
    assert_eq!(status.untrusted, ["Igniter"]);
    assert!(!status.mismatch_abort_enabled && status.mismatch_latched.is_empty());
    words[1] = 1 | 16; // SD counters own word 19 on other boards
    assert_eq!(decode_diagnostics(&words).unwrap().current_sense, None);
}
#[test]
fn service_faults_share_word_six_without_changing_the_watchdog_mask() {
    let mut words = [0u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[6] = 5;
    let d = decode_diagnostics(&words).unwrap();
    assert_eq!(d.watchdog_missing_mask, 5);
    assert!(d.service_faults.is_empty());
    words[6] = 5 | (0x0a << 16);
    let d = decode_diagnostics(&words).unwrap();
    assert_eq!(d.watchdog_missing_mask, 5);
    assert_eq!(
        d.service_faults,
        ["OTA storage unavailable", "Flight-state cache unavailable"]
    );
    words[6] = 0x80 << 16;
    assert_eq!(
        decode_diagnostics(&words).unwrap().service_faults,
        ["Service 7 unavailable"]
    );
    // Bit 4 (word 6 bit 20): GW/DAQ/AB/VB/PB TELEMETRY_SERVICE_SAFETY 0x10.
    words[6] = 3 | (0x10 << 16);
    let d = decode_diagnostics(&words).unwrap();
    assert_eq!(d.watchdog_missing_mask, 3);
    assert_eq!(
        d.service_faults,
        ["Safety message types not registered as urgent (retrying)"]
    );
    assert!(super::safety_types_not_urgent(1 << 20));
    assert!(!super::safety_types_not_urgent(0xFFEF_FFFF));
    let json = serde_json::to_value(
        decode_diagnostics(&[
            1, 0, 0, 0, 1000, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap(),
    )
    .unwrap();
    assert!(
        json.get("service_faults").is_none(),
        "omitted when every service started"
    );
}

#[test]
fn signed_temperature_extension_preserves_legacy_diagnostics() {
    let mut words = [0_u32; 24];
    words[0] = 1;
    words[4] = 1000;
    words[1] = 0xff;
    words[7] = 12345;
    words[23] = 42;
    let old = decode_diagnostics(&words).unwrap();
    assert_eq!(old.die_temperature_centi_c, None);
    words[1] |= (u32::from((-1234_i16) as u16) << 16) | 0x100 | (2 << 9);
    let mut extended = decode_diagnostics(&words).unwrap();
    assert_eq!(extended.die_temperature_centi_c, Some(-1234));
    assert_eq!(extended.die_temperature_sample_age_ms, 200);
    extended.die_temperature_centi_c = None;
    extended.die_temperature_sample_age_ms = 0;
    assert_eq!(old, extended); // every prior counter survives bit-for-bit
    words[1] = (u32::from(30000_u16) << 16) | 0x100;
    assert_eq!(
        decode_diagnostics(&words).unwrap().die_temperature_centi_c,
        None
    );
}
#[test]
fn dynamic_rows_count_outages_once_and_survive_snapshot_reload() {
    let mut h = Tracker::default();
    let t = Instant::now();
    assert!(h.snapshot(t, false).is_empty());
    h.observe("NEW_BOARD", t, 100);
    assert_eq!(h.snapshot(t, false)[0].reconnects, 0);
    let row = h.snapshot(at(t, 15_000), false).remove(0);
    assert!(!row.healthy);
    assert_eq!(row.disconnects, 1);
    assert_eq!(row.current_outage_ms, 3000);
    assert_eq!(h.snapshot(at(t, 16_000), false)[0].disconnects, 1);
    h.observe("NEW_BOARD", at(t, 17_000), 1); // UTC can move backwards.
    h.observe("NEW_BOARD", at(t, 18_000), 2);
    let row = h.snapshot(at(t, 18_000), false).remove(0);
    assert!(row.healthy);
    assert_eq!(row.reconnects, 1);
    assert_eq!(row.offline_ms, 5000);
}
#[test]
fn gap_is_detected_even_without_an_open_dashboard() {
    let mut h = Tracker::default();
    let t = Instant::now();
    h.observe("GW", t, 0);
    h.observe("GB", at(t, 20_000), 20_000);
    let rows = h.snapshot(at(t, 20_000), false);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].disconnects, 1);
    assert_eq!(rows[0].reconnects, 1);
}
#[test]
fn cached_discovery_does_not_fake_liveness_or_reconnection() {
    let mut h = Tracker::default();
    let t = Instant::now();
    h.announcement("RF", "rocket_comms", 1, 0, t, 100);
    h.announcement("RF", "rocket_comms", 1, 0, at(t, 20_000), 20_100);
    assert!(!h.snapshot(at(t, 20_000), false)[0].healthy);
    h.announcement("RF", "rocket_comms", 2, 0, at(t, 21_000), 21_100);
    assert_eq!(h.snapshot(at(t, 21_000), false)[0].reconnects, 1);
    h.announcement("GHOST", "rocket_comms", 1, 13_000, t, 100);
    assert_eq!(h.snapshot(at(t, 21_000), false).len(), 1);
}
#[test]
fn test_fire_filters_av_bay_and_dynamic_rocket_only_senders() {
    let mut h = Tracker::default();
    let t = Instant::now();
    for name in ["FC", "RF", "PB", "RRLS", "DAQB", "VB", "EXTRA", "SHARED"] {
        h.observe(name, t, 0);
    }
    h.membership("EXTRA", "rocket_comms");
    h.membership("SHARED", "rocket_comms");
    h.membership("SHARED", "umbilical_comms");
    let names: Vec<_> = h
        .snapshot(t, true)
        .into_iter()
        .map(|r| r.sender_id)
        .collect();
    assert_eq!(names, ["DAQ", "SHARED", "VB"]);
    assert_eq!(h.snapshot(t, false).len(), 8);
    h.clear();
    assert!(h.snapshot(t, false).is_empty());
}
