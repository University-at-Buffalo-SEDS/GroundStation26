use super::*;

/// Words as the DAQ builds them (daq_input_faults_report).
fn words(
    active: u16,
    latched: u16,
    episodes: [u16; 8],
    vmain: (u16, u16),
    chamber: (u16, u16),
    p6: (u16, u16),
    flags: u32,
) -> Vec<u32> {
    let mut w = vec![
        1 | flags,
        u32::from(active) | (u32::from(latched) << 16),
        0,
        0,
        0,
        0,
    ];
    for (i, n) in episodes.iter().enumerate() {
        w[2 + i / 2] |= u32::from(*n) << (16 * (i & 1));
    }
    w.push(u32::from(vmain.0) | (u32::from(vmain.1) << 16));
    w.push(u32::from(chamber.0) | (u32::from(chamber.1) << 16));
    w.push(u32::from(p6.0) | (u32::from(p6.1) << 16));
    w.push(12_500 | (50 << 16));
    w
}
const NONE: (u16, u16) = (NO_MV, NO_MV);
const HEALTHY: (u16, u16) = (14_180, 14_200);

fn decode(w: &[u32]) -> Report {
    Report::decode(w).unwrap()
}

#[test]
fn decode_reads_version_2_noise_excitation_and_frame_counters() {
    let mut w = words(0, 0, [0; 8], HEALTHY, (8, 17), NONE, 0x200);
    w[0] = 2 | 0x200;
    // KG1000 48 uV noise, +600 uV/min; KG50 unknown; chamber 120 uV, -3 uV/min;
    // no excitation monitor.
    w.extend([
        48 | (600 << 16),
        0x8000_FFFF,
        120 | (u32::from(-3i16 as u16) << 16),
        0x8000_FFFF,
    ]);
    w.extend([0xFFFF_FFFF, 2 | (7 << 16), 1 | (0 << 16), 770 | (930 << 16)]);
    let r = decode(&w);
    let v2 = r.v2.clone().unwrap();
    assert_eq!(
        v2.noise[0],
        ChannelNoise {
            noise_uv: Some(48),
            drift_uv_per_min: Some(600)
        }
    );
    assert_eq!(v2.noise[1], ChannelNoise::default());
    assert_eq!(
        v2.noise[2],
        ChannelNoise {
            noise_uv: Some(120),
            drift_uv_per_min: Some(-3)
        }
    );
    assert_eq!((v2.excitation_min_mv, v2.excitation_mv), (None, None));
    assert_eq!(
        (
            v2.frames_skipped,
            v2.slots_skipped,
            v2.scans_restarted,
            v2.device_recoveries
        ),
        (2, 7, 1, 0)
    );
    assert_eq!((v2.fast_scan_end_us, v2.slot_end_us), (770, 930));
    let status = r.status(0, true);
    assert_eq!(status.kg1000_noise.unwrap().noise_uv, Some(48));
    assert_eq!(status.adc_slots_skipped, Some(7));
    assert!(
        Report::decode(&w[..10]).is_none(),
        "version 2 must carry 18 words"
    );
    // Version-1 firmware still decodes, without the version-2 block.
    assert!(
        decode(&words(0, 0, [0; 8], HEALTHY, NONE, NONE, 0))
            .v2
            .is_none()
    );
}

#[test]
fn decode_reads_every_field_and_rejects_other_shapes() {
    let mut episodes = [0u16; 8];
    episodes[0] = 53;
    episodes[7] = 1;
    episodes[5] = 0xFFFF;
    let w = words(
        0x81,
        0xA1,
        episodes,
        (11_030, 11_100),
        (8, 17),
        (229, 1_137),
        0x300,
    );
    let r = decode(&w);
    assert!(r.kg50_p6 && r.chamber_seen);
    assert_eq!((r.active, r.latched), (0x81, 0xA1));
    assert_eq!(r.episodes[..8], episodes);
    assert_eq!((r.vmain_min_mv, r.vmain_mv), (Some(11_030), Some(11_100)));
    assert_eq!((r.chamber_min_mv, r.chamber_mv), (Some(8), Some(17)));
    assert_eq!(
        (r.p6_imbalance_max_mv, r.p6_common_mv),
        (Some(229), Some(1_137))
    );
    assert_eq!((r.supply_low_mv, r.chamber_floor_mv), (12_500, 50));
    let r = decode(&words(0, 0, [0; 8], NONE, NONE, NONE, 0));
    assert_eq!(
        (r.vmain_mv, r.chamber_mv, r.p6_common_mv),
        (None, None, None)
    );
    assert!(Report::decode(&w[..9]).is_none());
    let mut bad = w.clone();
    bad[0] = 4;
    assert!(Report::decode(&bad).is_none(), "unknown version");
    bad[0] = 3;
    assert!(Report::decode(&bad).is_none(), "version 3 needs 28 words");
    bad[0] = 2;
    assert!(Report::decode(&bad).is_none(), "version 2 needs 18 words");
    bad[0] = 1 | 0x800;
    assert!(Report::decode(&bad).is_none(), "unknown flag");
}

#[test]
fn status_lists_only_the_checks_that_apply() {
    let r = decode(&words(
        1,
        1,
        [3, 0, 0, 0, 0, 0, 0, 0],
        (11_030, 11_100),
        NONE,
        NONE,
        0,
    ));
    let status = r.status(250, true);
    let keys: Vec<_> = status.faults.iter().map(|f| f.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "supply_low",
            "kg1000_high_rail",
            "kg1000_low_rail",
            "kg50_high_rail",
            "kg50_low_rail"
        ]
    );
    assert!(status.faults[0].active && status.faults[0].latched && status.faults[0].episodes == 3);
    assert_eq!(status.received_age_ms, 250);
    let status = decode(&words(0, 0, [0; 8], HEALTHY, (8, 17), (4, 1_137), 0x300)).status(0, true);
    assert_eq!(status.faults.len(), 8);
    assert_eq!(status.p6_common_mv, Some(1_137));
}

#[test]
fn alert_text_is_plain_language_with_values_and_next_step() {
    let r = decode(&words(
        1,
        1,
        [14, 0, 0, 0, 0, 0, 0, 0],
        (11_060, 11_100),
        (8, 12),
        (229, 1_137),
        0x300,
    ));
    assert_eq!(
        r.alert_text(Fault::SupplyLow, false, 14),
        "DAQ supply dropped to 11.1 V (14 dips in 60 s, limit 12.5 V) — check DAQ power/ground connector. Load-cell and chamber readings shift while it is low."
    );
    assert!(
        r.alert_text(Fault::SupplyLow, true, 1)
            .contains("(1 dip in 60 s")
    );
    let chamber = r.alert_text(Fault::ChamberNoSignal, false, 0);
    assert_eq!(
        chamber,
        "Chamber pressure transducer reads 0.01 V — no signal during the burn; check P4 wiring (signal P4/3) and +12VA excitation on P4/6 (if no chamber PT is connected, mark it not installed)."
    );
    assert!(
        !chamber.contains("vented"),
        "the DAQ no longer reports a vented transducer at rest"
    );
    assert!(chamber.contains("+12VA excitation on P4/6"));
    let p6 = r.alert_text(Fault::P6LegImbalance, true, 0);
    assert!(
        p6.contains("briefly disagreed by 0.2 V") && p6.contains("P6/3"),
        "{p6}"
    );
    assert!(
        r.alert_text(Fault::P6CommonMode, false, 0)
            .contains("1.1 V mean")
    );
    let rail = r.alert_text(Fault::Kg1000LowRail, false, 0);
    assert_eq!(
        rail,
        "1000 kg load cell (P7) input is at its amplifier low rail on the DAQ — Open bridge lead: check the P7 load-cell connector."
    );
    assert!(
        r.alert_text(Fault::Kg50HighRail, true, 0)
            .starts_with("50 kg load cell (P6 differential) input briefly hit its high rail")
    );
}

fn observe(t: &mut AlertTracker, w: &[u32], now: i64) -> Vec<String> {
    t.observe(&decode(w), now, true, |_| true)
        .into_iter()
        .map(|a| a.text)
        .collect()
}

#[test]
fn supply_dips_alert_once_per_holdoff_with_the_running_count() {
    let mut t = AlertTracker::default();
    assert!(observe(&mut t, &words(0, 0, [0; 8], HEALTHY, NONE, NONE, 0), 0).is_empty());
    let mut n = [0u16; 8];
    n[0] = 1;
    // A one-sample dip between reports: counted, latched, not active.
    let alerts = observe(
        &mut t,
        &words(0, 1, n, (11_060, 14_180), NONE, NONE, 0),
        1_000,
    );
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].starts_with("DAQ supply dropped to 11.1 V (1 dip in 60 s"),
        "{}",
        alerts[0]
    );
    // More dips inside the holdoff: no repeat.
    for (i, at) in (2_000..30_000).step_by(2_000).enumerate() {
        n[0] = 2 + i as u16;
        assert!(observe(&mut t, &words(0, 1, n, (11_050, 14_200), NONE, NONE, 0), at).is_empty());
    }
    // After the holdoff, the alert carries the 60 s count.
    n[0] += 1;
    let alerts = observe(
        &mut t,
        &words(0, 1, n, (11_040, 14_200), NONE, NONE, 0),
        31_000,
    );
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].contains(&format!("({} dips in 60 s", n[0])),
        "{}",
        alerts[0]
    );
    // Quiet reports raise nothing.
    assert!(observe(&mut t, &words(0, 0, n, HEALTHY, NONE, NONE, 0), 32_000).is_empty());
}

#[test]
fn an_active_fault_alerts_once_and_not_again_while_it_stays_active() {
    let mut t = AlertTracker::default();
    let mut n = [0u16; 8];
    n[7] = 1;
    let chamber = words(0x80, 0x80, n, HEALTHY, (8, 12), NONE, 0x200);
    let first = observe(&mut t, &chamber, 0);
    assert_eq!(first.len(), 1);
    assert!(first[0].starts_with("Chamber pressure transducer reads 0.01 V"));
    for at in (1_000..200_000).step_by(1_000) {
        assert!(
            observe(&mut t, &chamber, at).is_empty(),
            "still the same episode at {at}"
        );
    }
    // Cleared, then back after the holdoff: a new alert.
    let clear = words(0, 0, n, HEALTHY, (1_200, 1_250), NONE, 0x200);
    assert!(observe(&mut t, &clear, 200_000).is_empty());
    n[7] = 2;
    assert_eq!(
        observe(
            &mut t,
            &words(0x80, 0x80, n, HEALTHY, (8, 9), NONE, 0x200),
            260_000
        )
        .len(),
        1
    );
}

#[test]
fn without_a_chamber_pt_installed_the_chamber_fault_is_neither_listed_nor_announced() {
    let mut n = [0u16; 8];
    n[7] = 1;
    // The 2026-11-16 fire: no chamber PT connected, CH6 at 0.01 V in the burn.
    let chamber = words(
        0x81,
        0x81,
        [1, 0, 0, 0, 0, 0, 0, 1],
        (11_050, 11_100),
        (8, 12),
        NONE,
        0x200,
    );
    let mut t = AlertTracker::default();
    let alerts = t.observe(&decode(&chamber), 0, false, |_| true);
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(
        alerts[0].starts_with("DAQ supply dropped"),
        "other faults still alert: {alerts:?}"
    );
    for at in (1_000..60_000).step_by(1_000) {
        assert!(t.observe(&decode(&chamber), at, false, |_| true).is_empty());
    }
    let status = decode(&chamber).status(0, false);
    assert!(!status.chamber_pt_installed);
    assert!(status.faults.iter().all(|f| f.key != "chamber_no_signal"));
    assert_eq!(status.chamber_mv, Some(12), "the reading is still shown");
    // Installed: the same report is listed and announced.
    let status = decode(&chamber).status(0, true);
    assert!(status.chamber_pt_installed);
    assert!(
        status
            .faults
            .iter()
            .any(|f| f.key == "chamber_no_signal" && f.active)
    );
    let alerts = AlertTracker::default().observe(
        &decode(&words(0x80, 0x80, n, HEALTHY, (8, 12), NONE, 0x200)),
        0,
        true,
        |_| true,
    );
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].contains("no signal during the burn")
            && alerts[0].contains("mark it not installed")
    );
}

#[test]
fn a_brief_chamber_or_excitation_dip_is_not_an_alert() {
    let mut t = AlertTracker::default();
    observe(
        &mut t,
        &words(0, 0, [0; 8], HEALTHY, (1_000, 1_000), (4, 1_137), 0x300),
        0,
    );
    let mut n = [0u16; 8];
    n[6] = 1;
    n[7] = 1;
    assert!(
        observe(
            &mut t,
            &words(0, 0xC0, n, HEALTHY, (30, 1_000), (4, 1_137), 0x300),
            1_000
        )
        .is_empty()
    );
}

#[test]
fn rail_reports_defer_to_the_live_sample_rail_alert() {
    let mut t = AlertTracker::default();
    observe(&mut t, &words(0, 0, [0; 8], HEALTHY, NONE, NONE, 0), 0);
    let mut n = [0u16; 8];
    n[1] = 1;
    let railed = words(0x02, 0x02, n, HEALTHY, NONE, NONE, 0);
    // The station already alerted from the live KG1000 samples.
    let mut asked = Vec::new();
    let alerts = t.observe(&decode(&railed), 1_000, true, |sensor| {
        asked.push(sensor.to_string());
        false
    });
    assert!(alerts.is_empty());
    assert_eq!(asked, ["KG1000"]);
    // A brief rail the live stream never showed is announced once.
    n[1] = 2;
    let brief = words(0, 0x02, n, HEALTHY, NONE, NONE, 0);
    let alerts = t.observe(&decode(&brief), 2_000, true, |sensor| sensor == "KG1000");
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].contains("briefly hit its ADC full-scale rail"),
        "{}",
        alerts[0]
    );
}

#[test]
fn a_daq_reboot_restarts_counting_without_a_burst() {
    let mut t = AlertTracker::default();
    let mut n = [0u16; 8];
    n[0] = 40;
    observe(&mut t, &words(0, 0, n, HEALTHY, NONE, NONE, 0), 0);
    // Rebooted: counters back near zero, nothing latched.
    n[0] = 0;
    assert!(observe(&mut t, &words(0, 0, n, HEALTHY, NONE, NONE, 0), 1_000).is_empty());
    n[0] = 1;
    let alerts = observe(
        &mut t,
        &words(0, 1, n, (11_100, 14_200), NONE, NONE, 0),
        2_000,
    );
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].contains("(1 dip in 60 s"), "{}", alerts[0]);
}

/// The test-fire pattern: dips every few seconds over 2 minutes give one
/// alert per 30 s, each with the dips of the last minute.
#[test]
fn fire_dip_pattern_is_debounced() {
    let dips_at = [
        327.0, 327.5, 340.5, 344.0, 351.0, 351.5, 352.0, 352.7, 353.2, 354.7, 356.7, 371.0, 374.0,
        379.0, 380.7, 381.5, 382.0, 400.5, 405.0, 408.0, 409.0, 410.7, 411.5, 413.0, 413.7, 414.7,
        415.7, 420.2, 421.2, 423.0, 424.0, 425.2, 428.0, 429.0, 429.5, 431.2, 431.7, 434.7, 443.0,
        443.5, 445.0, 449.0, 451.0,
    ];
    let mut t = AlertTracker::default();
    let mut count = 0u16;
    let mut alerts = Vec::new();
    for second in 320..460 {
        let new = dips_at
            .iter()
            .filter(|d| **d >= f64::from(second) && **d < f64::from(second + 1))
            .count() as u16;
        count += new;
        let mut n = [0u16; 8];
        n[0] = count;
        let latched = u16::from(new > 0);
        let w = words(
            0,
            latched,
            n,
            (if new > 0 { 11_050 } else { 14_180 }, 14_200),
            NONE,
            NONE,
            0,
        );
        alerts.extend(observe(&mut t, &w, i64::from(second) * 1_000));
    }
    assert!((4..=6).contains(&alerts.len()), "{alerts:#?}");
    assert!(
        alerts
            .iter()
            .all(|a| a.starts_with("DAQ supply dropped to 11.1 V"))
    );
    assert!(
        alerts
            .iter()
            .any(|a| a.contains("dips in 60 s") && !a.contains("(1 dip")),
        "{alerts:#?}"
    );
}

/// A version-3 report: the v2 words of `words(..)` plus words 18-26.
fn v3w(
    active: u16,
    latched: u16,
    now: u16,
    over_latched: u16,
    low: u16,
    counts: [u16; 10],
    vdda: (u16, u16),
) -> Vec<u32> {
    let mut w = words(0, 0, [0; 8], HEALTHY, NONE, NONE, 0);
    w[0] = 3;
    w[1] = u32::from(active) | (u32::from(latched) << 16);
    w.extend([0x8000_FFFF; 4]);
    w.extend([0xFFFF_FFFF, 0, 0, 0]);
    w.push(u32::from(now) | (u32::from(over_latched) << 16));
    w.push(u32::from(low));
    for pair in counts.chunks(2) {
        w.push(u32::from(pair[0]) | (u32::from(pair[1]) << 16));
    }
    w.push(u32::from(vdda.0) | (u32::from(vdda.1) << 16));
    w.push(0);
    w.push(2_200 | (1 << 16));
    assert_eq!(w.len(), WORDS);
    w
}
const OK_VDDA: (u16, u16) = (3_302, 3_300);

#[test]
fn decode_reads_version_3_over_range_counters_and_vdda() {
    let mut counts = [0u16; 10];
    counts[0] = 812;
    counts[9] = 0xFFFF;
    let mut w = v3w(0x301, 0x300, 0x201, 0x241, 0x200, counts, (3_512, 3_470));
    w[26] = 2 | (5 << 16);
    let r = decode(&w);
    assert_eq!(r.version, 3);
    assert_eq!(
        (r.active, r.latched),
        (0x301, 0x300),
        "fault bits 8 and 9 are kept"
    );
    assert_eq!((r.episodes[8], r.episodes[9]), (2, 5));
    let v3 = r.v3.clone().unwrap();
    assert_eq!(
        (v3.over_now, v3.over_latched, v3.over_low),
        (0x201, 0x241, 0x200)
    );
    assert_eq!(v3.over_counts, counts);
    assert_eq!((v3.vdda_max_mv, v3.vdda_mv), (Some(3_512), Some(3_470)));
    assert!(r.v2.is_some(), "words 0-17 are exactly v2");
    let status = r.status(0, true);
    assert_eq!(status.vdda_v, Some(Volts(3.47)));
    assert_eq!(status.vdda_max_v, Some(Volts(3.512)));
    let keys: Vec<_> = status.faults.iter().map(|f| f.key.as_str()).collect();
    assert!(keys.contains(&"vdda_high") && keys.contains(&"vdda_low"));
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(
        json["vdda_v"].as_f64().map(|v| (v * 1000.0).round()),
        Some(3470.0)
    );
    assert!(json["adc_channels"].as_array().unwrap().is_empty());
    // No reading.
    let r = decode(&v3w(0, 0, 0, 0, 0, [0; 10], (NO_MV, NO_MV)));
    assert_eq!(r.status(0, true).vdda_v, None);
    // v1 and v2 carry no over-range information and no VDDA faults.
    let v2 = &w[..WORDS_V2];
    let mut v2 = v2.to_vec();
    v2[0] = 2;
    v2[1] = 0x01 | (0x01 << 16);
    let r = decode(&v2);
    assert!(r.v3.is_none() && r.over_range_bits() == 0);
    assert!(
        r.status(0, true)
            .faults
            .iter()
            .all(|f| !f.key.starts_with("vdda"))
    );
    assert!(
        decode(&words(0, 0, [0; 8], HEALTHY, NONE, NONE, 0))
            .v3
            .is_none()
    );
    assert!(
        Report::decode(&w[..WORDS_V2]).is_none(),
        "version 3 must carry 28 words"
    );
    let mut v2_high = v2.clone();
    v2_high[1] = 0x100 | (0x100 << 16);
    assert_eq!(
        decode(&v2_high).active,
        0,
        "bits above 7 mean nothing before version 3"
    );
}

#[test]
fn over_range_counters_accumulate_across_wrap_and_reboot() {
    let mut t = AlertTracker::default();
    let mut counts = [0u16; 10];
    counts[0] = 65_000;
    t.observe(
        &decode(&v3w(0, 0, 1, 1, 0, counts, OK_VDDA)),
        0,
        true,
        |_| true,
    );
    counts[0] = 500; // wrapped: 65536 - 65000 + 500 new conversions
    t.observe(
        &decode(&v3w(0, 0, 1, 1, 0, counts, OK_VDDA)),
        1_000,
        true,
        |_| true,
    );
    let ch = t.adc_channels(1_000);
    assert_eq!(ch.len(), 1);
    assert_eq!(ch[0].key, "kg1000");
    assert_eq!(ch[0].label, "KG1000 (CH0)");
    assert_eq!(ch[0].count_total, 65_000 + 1_036);
    assert_eq!(ch[0].count_recent, 65_000 + 1_036);
    assert_eq!(ch[0].first_over_range_ms, Some(0));
    assert!(ch[0].over_range_now && ch[0].latched && !ch[0].low);
    // A DAQ reboot (fault episode counters back to 0): counts since boot are new.
    let mut w = v3w(0, 0, 0, 0, 0, counts, OK_VDDA);
    let mut eps = w.clone();
    eps[2] = 7;
    t.observe(&decode(&eps), 2_000, true, |_| true);
    w[20] = 30;
    t.observe(&decode(&w), 3_000, true, |_| true);
    let ch = t.adc_channels(3_000);
    assert_eq!(ch[0].count_total, 66_036 + 30);
    assert!(!ch[0].over_range_now && ch[0].first_over_range_ms.is_none());
    assert_eq!(ch[0].last_over_range_ms, Some(3_000));
    // The recent count covers 60 s; the list keeps it 10 minutes.
    assert_eq!(t.adc_channels(64_000)[0].count_recent, 0);
    assert_eq!(t.adc_channels(64_000)[0].count_total, 66_066);
    assert!(t.adc_channels(3_000 + ADC_LIST_WINDOW_MS).is_empty());
}

#[test]
fn over_range_warns_once_per_episode_with_holdoff() {
    let mut t = AlertTracker::default();
    let quiet = v3w(0, 0, 0, 0, 0, [0; 10], OK_VDDA);
    assert!(t.observe(&decode(&quiet), 0, true, |_| true).is_empty());
    let mut counts = [0u16; 10];
    counts[0] = 812;
    let alerts = t.observe(
        &decode(&v3w(0, 0, 1, 1, 0, counts, OK_VDDA)),
        1_000,
        true,
        |_| true,
    );
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(!alerts[0].critical);
    assert_eq!(
        alerts[0].text,
        "DAQ ADC over range: KG1000 (CH0) for 1.0 s (above +full scale, 812 conversions) — its value is shown as OVR, not a number, until it returns to range."
    );
    // Still over range: no repeat.
    for at in (2_000..20_000).step_by(1_000) {
        counts[0] += 1000;
        assert!(
            t.observe(
                &decode(&v3w(0, 0, 1, 1, 0, counts, OK_VDDA)),
                at,
                true,
                |_| true
            )
            .is_empty()
        );
    }
    // Clears, comes back inside the holdoff: no alert; after it: alert.
    assert!(
        t.observe(
            &decode(&v3w(0, 0, 0, 0, 0, counts, OK_VDDA)),
            20_000,
            true,
            |_| true
        )
        .is_empty()
    );
    assert!(
        t.adc_channels(20_000)[0].first_over_range_ms.is_none(),
        "cleared"
    );
    counts[0] += 5;
    assert!(
        t.observe(
            &decode(&v3w(0, 0, 1, 1, 1, counts, OK_VDDA)),
            25_000,
            true,
            |_| true
        )
        .is_empty()
    );
    assert!(
        t.observe(
            &decode(&v3w(0, 0, 0, 0, 0, counts, OK_VDDA)),
            26_000,
            true,
            |_| true
        )
        .is_empty()
    );
    counts[0] += 3;
    let alerts = t.observe(
        &decode(&v3w(0, 0, 0, 1, 0, counts, OK_VDDA)),
        60_000,
        true,
        |_| true,
    );
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].starts_with("DAQ ADC over range: KG1000 (CH0) briefly"),
        "{}",
        alerts[0].text
    );
    // Below -full scale.
    let alerts = t.observe(
        &decode(&v3w(0, 0, 1 << 1, 1 << 1, 1 << 1, counts, OK_VDDA)),
        61_000,
        true,
        |_| true,
    );
    assert!(
        alerts[0].contains("KG50 AMP2 (CH1)") && alerts[0].contains("below \u{2212}full scale"),
        "{}",
        alerts[0].text
    );
}

#[test]
fn chamber_over_range_in_the_burn_is_critical() {
    let chamber = 1u16 << CHAMBER_BIT;
    let report = decode(&v3w(0, 0, chamber, chamber, 0, [0; 10], OK_VDDA));
    let ctx = |in_burn, installed| Context {
        chamber_pt_installed: installed,
        in_burn,
        ..Context::default()
    };
    let alerts = AlertTracker::default().observe_in(&report, 0, ctx(true, true), |_| true);
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].critical);
    assert!(
        alerts[0].contains("Chamber PT (CH6)")
            && alerts[0].contains("overpressure or sensor fault"),
        "{}",
        alerts[0].text
    );
    // Outside the burn (or with no PT installed): a warning.
    let alerts = AlertTracker::default().observe_in(&report, 0, ctx(false, true), |_| true);
    assert!(!alerts[0].critical);
    let alerts = AlertTracker::default().observe_in(&report, 0, ctx(true, false), |_| true);
    assert!(!alerts[0].critical);
    // The burn window around T0.
    assert!(in_burn_window(Some(10_000), 9_000) && in_burn_window(Some(10_000), 30_000));
    assert!(!in_burn_window(Some(10_000), 8_999) && !in_burn_window(Some(10_000), 30_001));
    assert!(!in_burn_window(None, 0));
}

#[test]
fn vdda_high_names_the_correlated_channel_and_escalates_above_3v6() {
    let high = Fault::VddaHigh.bit();
    let mut t = AlertTracker::default();
    t.observe(
        &decode(&v3w(0, 0, 0, 0, 0, [0; 10], OK_VDDA)),
        0,
        true,
        |_| true,
    );
    let mut counts = [0u16; 10];
    counts[0] = 40;
    let alerts = t.observe(
        &decode(&v3w(high, high, 1, 1, 0, counts, (3_480, 3_470))),
        1_000,
        true,
        |_| true,
    );
    let vdda: Vec<_> = alerts.iter().filter(|a| a.contains("+3V3A")).collect();
    assert_eq!(vdda.len(), 1, "{alerts:?}");
    assert!(!vdda[0].critical);
    assert_eq!(
        vdda[0].text,
        "DAQ +3V3A high (3.48 V): likely clamp injection from a saturated analog front end (KG1000 over range) — now KG1000 (CH0) over range."
    );
    // Rising past 3.6 V in the same episode: one critical alert.
    let alerts = t.observe(
        &decode(&v3w(high, high, 1, 1, 0, counts, (3_650, 3_610))),
        2_000,
        true,
        |_| true,
    );
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(alerts[0].critical);
    assert!(
        alerts[0].contains("3.65 V")
            && alerts[0].contains("exceeds the 3.6 V operating limit; hardware stress risk")
    );
    assert!(
        t.observe(
            &decode(&v3w(high, high, 1, 1, 0, counts, (3_650, 3_610))),
            3_000,
            true,
            |_| true
        )
        .is_empty()
    );
    // With no channel over range the text says so.
    let r = decode(&v3w(high, high, 0, 0, 0, [0; 10], (3_460, 3_455)));
    assert!(
        r.alert_text(Fault::VddaHigh, false, 0)
            .contains("no ADC channel over range")
    );
    let low = decode(&v3w(
        Fault::VddaLow.bit(),
        Fault::VddaLow.bit(),
        0,
        0,
        0,
        [0; 10],
        (3_120, 3_100),
    ));
    let alerts = AlertTracker::default().observe(&low, 0, true, |_| true);
    assert_eq!(alerts.len(), 1);
    assert!(
        alerts[0].starts_with("DAQ +3V3A low (3.10 V)"),
        "{}",
        alerts[0].text
    );
}

#[test]
fn word_27_reference_decodes_and_a_lasting_mismatch_warns_once() {
    let mut w = v3w(0, 0, 0, 0, 0, [0; 10], OK_VDDA);
    let r = decode(&w);
    assert_eq!(
        r.v3.as_ref().map(|v| (v.mcp_vref_mv, v.mcp_vref_source)),
        Some((2_200, VrefSource::Station))
    );
    let status = r.status(0, true);
    assert_eq!(status.mcp_vref_v, Some(Volts(2.2)));
    assert_eq!(status.mcp_vref_source.as_deref(), Some("station"));
    w[27] = 2_400 | (1 << 17);
    assert_eq!(
        decode(&w).status(0, true).mcp_vref_source.as_deref(),
        Some("flash")
    );
    w[27] = 2_400;
    assert_eq!(
        decode(&w).status(0, true).mcp_vref_source.as_deref(),
        Some("default")
    );
    // DAQ still on the nominal 2.4 V, station set to 2.2 V.
    let ctx = Context {
        station_mcp_vref_mv: Some(2_200),
        ..Context::default()
    };
    let mut t = AlertTracker::default();
    let report = decode(&w);
    for at in (0..10_000).step_by(1_000) {
        assert!(
            t.observe_in(&report, at, ctx, |_| true).is_empty(),
            "not yet 10 s at {at}"
        );
    }
    let alerts = t.observe_in(&report, 10_000, ctx, |_| true);
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].starts_with("DAQ MCP3564R reference is 2.400 V (compiled nominal) but the station setting is 2.200 V"), "{}", alerts[0].text);
    assert!(
        t.observe_in(&report, 60_000, ctx, |_| true).is_empty(),
        "once per mismatch"
    );
    // Within 5 mV: fine.
    w[27] = 2_204 | (1 << 16);
    assert!(t.observe_in(&decode(&w), 70_000, ctx, |_| true).is_empty());
    assert!(t.observe_in(&decode(&w), 90_000, ctx, |_| true).is_empty());
}

#[test]
fn supply_low_text_notes_the_vdda_corrected_vmain_when_vdda_is_high() {
    let mut w = v3w(0x101, 0x101, 1, 1, 0, [0; 10], (3_500, 3_480));
    w[6] = 11_060 | (11_100 << 16);
    let text = decode(&w).alert_text(Fault::SupplyLow, false, 1);
    assert!(
        text.contains("VMAIN reading is now VDDA-corrected")
            && text.contains("VDDA measurement artifact"),
        "{text}"
    );
    w[1] = 1 | (1 << 16);
    assert!(
        !decode(&w)
            .alert_text(Fault::SupplyLow, false, 1)
            .contains("VDDA")
    );
}

#[test]
fn flag_bit_10_names_p5_as_the_1000_kg_input() {
    let w = words(0x0001, 0, [0; 8], HEALTHY, HEALTHY, NONE, 0x200 | 0x400);
    let report = decode(&w);
    assert!(report.kg1000_p5);
    assert!(report.status(0, true).kg1000_p5);
    let text = report.alert_text(Fault::Kg1000HighRail, false, 0);
    assert!(
        text.contains("1000 kg load cell (P5 differential)"),
        "{text}"
    );
    let amp1 = decode(&words(0x0001, 0, [0; 8], HEALTHY, HEALTHY, NONE, 0x200));
    assert!(!amp1.kg1000_p5);
    assert!(
        amp1.alert_text(Fault::Kg1000HighRail, false, 0)
            .contains("1000 kg load cell (P7)")
    );
    // Bits above 10 are still not this wire format.
    assert!(Report::decode(&words(0, 0, [0; 8], HEALTHY, HEALTHY, NONE, 0x800)).is_none());
}
