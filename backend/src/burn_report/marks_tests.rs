//! Readings marked unreliable for a fire (marks.rs): made-up stand burns
//! only, plus the fire archive's shipped marks.
use super::kg1000_range_tests::{STAND, T0, inputs_of, meta, profile};
use super::marks::{FLAG, FireMarks, MATCH_MS, UnreliableReadings};
use super::tests::burn;
use super::*;

const PEAK_N: f64 = 3_000.0;

/// A made-up burn of 3 kN whose 1000 kg cell reads 200 kg too high from 0.70
/// to 0.85 s: a change held for many readings, so the screen keeps it (as it
/// keeps the 390 kg reading at 0.783 s on 11-16).
fn bumped() -> (Vec<(f64, f64)>, Vec<(f64, f64)>) {
    let (mut k1k, k50, _) = burn(&STAND, profile(PEAK_N));
    for p in &mut k1k {
        if (0.70..=0.85).contains(&p.0) {
            p.1 += 200.0;
        }
    }
    (k1k, k50)
}

fn mark(channel: &str, from_s: f64, to_s: f64) -> UnreliableReadings {
    UnreliableReadings {
        channel: channel.into(),
        from_s,
        to_s,
        reason: "open lead in the first second".into(),
        fire_id: None,
    }
}

fn fire(ignition_ms: i64, readings: Vec<UnreliableReadings>) -> FireMarks {
    FireMarks {
        fire_id: "made-up_fire".into(),
        ignition_ms,
        readings,
    }
}

#[test]
fn marked_kg1000_readings_leave_the_peak_and_the_report_says_so() {
    let (k1k, k50) = bumped();
    let plain = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    assert!(
        plain.peak_thrust_n > PEAK_N * 1.3,
        "the bump sets the peak: {}",
        plain.peak_thrust_n
    );
    assert!(plain.unreliable_readings.is_empty());
    assert!(!plain.quality_flags.iter().any(|f| f.code == FLAG));

    let mut inputs = inputs_of(&k1k, &k50);
    inputs.marks = vec![fire(T0 + 114, vec![mark("kg1000", 0.0, 1.0)])];
    let report = compute(&inputs, meta()).unwrap();
    assert!(
        (report.peak_thrust_n - PEAK_N).abs() / PEAK_N < 0.04,
        "peak {} vs {PEAK_N}",
        report.peak_thrust_n
    );
    // The impulse is bridged over the first second, never built on the bump.
    assert!(report.total_impulse_ns < plain.total_impulse_ns);
    assert!(report.startup_fill_impulse_ns > 0.0);
    assert_eq!(report.unreliable_readings.len(), 1);
    assert_eq!(
        report.unreliable_readings[0].fire_id.as_deref(),
        Some("made-up_fire")
    );
    let flag = report
        .quality_flags
        .iter()
        .find(|f| f.code == FLAG)
        .unwrap();
    assert_eq!(flag.severity, "warn");
    assert!(
        flag.message.contains("made-up_fire")
            && flag
                .message
                .contains("KG1000 readings T+0.00 to T+1.00 s (")
            && flag.message.contains("open lead in the first second")
            && flag.message.contains("peak thrust"),
        "{}",
        flag.message
    );
    let gap = report
        .quality_flags
        .iter()
        .find(|f| f.code == "kg1000_startup_gap")
        .unwrap();
    assert!(gap.message.contains("marked unreliable"), "{}", gap.message);
    // Served and read back.
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["unreliable_readings"][0]["to_s"], 1.0);
    let back: BurnReport = serde_json::from_value(json).unwrap();
    assert_eq!(back.unreliable_readings, report.unreliable_readings);
}

#[test]
fn another_fires_marks_change_nothing() {
    let (k1k, k50) = bumped();
    let plain = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    let mut inputs = inputs_of(&k1k, &k50);
    inputs.marks = vec![
        fire(T0 + MATCH_MS + 1, vec![mark("kg1000", 0.0, 1.0)]),
        fire(T0 - 3_600_000, vec![mark("kg1000", 0.0, 9.0)]),
    ];
    let report = compute(&inputs, meta()).unwrap();
    assert_eq!(report, plain);
    // Reports without the field read as before and serve no key.
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("unreliable_readings")
            .is_none()
    );
}

#[test]
fn marks_never_make_neighbours_suspect_and_other_reasons_stay() {
    let cfg = thrust::Config {
        marked_kg1000: vec![(0.10, 0.20)],
        ..Default::default()
    };
    // 100 Hz at 300 kg, a clamp reading at 0.15 s inside the span.
    let raw: Vec<(f64, f64)> = (0..60)
        .map(|i| {
            let t = i as f64 / 100.0;
            (t, if i == 15 { f64::INFINITY } else { 300.0 })
        })
        .collect();
    let s = thrust::screen_kg1000(&raw, &cfg);
    let reason = |t: f64| {
        s.dropped
            .iter()
            .find(|d| (d.0 - t).abs() < 1e-9)
            .map(|d| d.2)
    };
    assert_eq!(reason(0.15), Some("rail"));
    assert_eq!(reason(0.14), Some("near_rail"));
    assert_eq!(reason(0.10), Some("marked"));
    assert_eq!(reason(0.20), Some("marked"));
    assert_eq!(
        reason(0.21),
        None,
        "next to a marked reading is not suspect"
    );
    assert_eq!(s.count("marked"), 6);
}

#[test]
fn marked_kg50_readings_are_left_out_and_bad_marks_are_not_applied() {
    let (k1k, mut k50, _) = burn(&STAND, profile(PEAK_N));
    // The lifted rocket's KG50 reads 30 kg from 2.0 to 2.5 s: taken as
    // load back on the fill cell, it takes about 150 N s off the impulse.
    for p in &mut k50 {
        if (2.0..=2.5).contains(&p.0) {
            p.1 += 30.0;
        }
    }
    let bumped = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    let mut inputs = inputs_of(&k1k, &k50);
    inputs.marks = vec![fire(
        T0,
        vec![
            mark("kg50", 1.9, 2.6),
            mark("chamber", 0.0, 1.0),
            mark("kg1000", 2.0, 1.0),
            mark("kg1000", f64::NAN, 1.0),
        ],
    )];
    let report = compute(&inputs, meta()).unwrap();
    assert!(
        report.total_impulse_ns > bumped.total_impulse_ns + 100.0,
        "{} vs {}",
        report.total_impulse_ns,
        bumped.total_impulse_ns
    );
    assert_eq!(report.unreliable_readings.len(), 1, "only the usable mark");
    let flag = report
        .quality_flags
        .iter()
        .find(|f| f.code == FLAG)
        .unwrap();
    assert!(
        flag.message.contains("KG50 readings T+1.90 to T+2.60 s")
            && flag
                .message
                .contains("3 mark(s) of this fire were not applied"),
        "{}",
        flag.message
    );
    // Only marks that cannot be applied: the same numbers, with the flag.
    let mut inputs = inputs_of(&k1k, &k50);
    inputs.marks = vec![fire(T0, vec![mark("chamber", 0.0, 1.0)])];
    let report = compute(&inputs, meta()).unwrap();
    assert_eq!(report.total_impulse_ns, bumped.total_impulse_ns);
    assert!(report.unreliable_readings.is_empty());
    let flag = report
        .quality_flags
        .iter()
        .find(|f| f.code == FLAG)
        .unwrap();
    assert!(
        flag.message
            .starts_with("1 mark(s) of this fire were not applied"),
        "{}",
        flag.message
    );
}

/// The shipped seeds carry the 2026-11-16 fire's mark; a station that archived
/// the seed before gets it at the next start, and recomputes read it.
#[test]
fn the_archive_carries_the_marks_to_the_reports() {
    let shipped = crate::fire_archive::shipped_marks();
    assert_eq!(shipped.len(), 1);
    assert_eq!(shipped[0].fire_id, "2026-11-16_static_fire");
    assert_eq!(
        shipped[0].readings,
        vec![UnreliableReadings {
            reason: shipped[0].readings[0].reason.clone(),
            ..mark("kg1000", 0.0, 1.0)
        }]
    );
    assert!(shipped[0].readings[0].reason.contains("T+0.78 s"));

    let data = super::tests::temp_root("marks-archive");
    crate::fire_archive::ensure_seeded(&data).unwrap();
    assert_eq!(crate::fire_archive::marks(&data), shipped);
    // A seed archived before the marks were shipped gets them.
    let path = data.join("fire_archive/2026-11-16_static_fire/fire.json");
    let mut stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored
        .as_object_mut()
        .unwrap()
        .remove("unreliable_readings");
    std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    assert!(crate::fire_archive::marks(&data).is_empty());
    crate::fire_archive::ensure_seeded(&data).unwrap();
    assert_eq!(crate::fire_archive::marks(&data), shipped);
    // A record without marks serves no key.
    let other = data.join("fire_archive/2026-10-31_static_fire/fire.json");
    assert!(
        !std::fs::read_to_string(other)
            .unwrap()
            .contains("unreliable_readings")
    );
}
