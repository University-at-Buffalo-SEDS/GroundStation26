//! The 1000 kg cell's readings up to its rated load are thrust. Made-up stand
//! burns only (no fire data): the 50 kg cell carries the rocket, the 1000 kg
//! cell takes the thrust above its weight.
use super::tests::{Stand, burn};
use super::*;

pub(crate) const T0: i64 = 1_900_000_000_000;

pub(crate) fn meta() -> Meta {
    Meta {
        id: "made-up".into(),
        capture_id: None,
        capture_label: "made-up burn".into(),
        mode: "test_fire".into(),
        simulated: false,
        created_ms: 0,
        motor_setup: None,
    }
}

/// The station's telemetry rows of a made-up burn, the main valve open at T0.
pub(crate) fn inputs_of(k1k: &[(f64, f64)], k50: &[(f64, f64)]) -> Inputs {
    let mut inputs = Inputs {
        valve_open_ms: vec![T0],
        ..Default::default()
    };
    let at = |t: f64| T0 + (t * 1000.0).round() as i64;
    for (t, v) in k1k {
        inputs.push_gs(at(*t), "LOADCELL_WEIGHT_KG", "DAQ", &[Some(*v)]);
    }
    for (t, v) in k50 {
        inputs.push_gs(at(*t), "LOADCELL_50_WEIGHT_KG", "DAQ", &[Some(*v)]);
    }
    inputs
}

pub(crate) const STAND: Stand = Stand {
    hanging_kg: 40.0,
    prop_kg: 8.0,
    tare: 0.0,
    gap_s: 0.04,
    hz: 200.0,
};

/// A burn of `peak_n` for 2.7 s, then a 3 s fall to zero.
pub(crate) fn profile(peak_n: f64) -> impl Fn(f64) -> f64 {
    move |t: f64| {
        if t < 0.1 {
            0.0
        } else if t < 0.3 {
            peak_n * (t - 0.1) / 0.2
        } else if t < 3.0 {
            peak_n
        } else if t < 6.0 {
            peak_n * (1.0 - (t - 3.0) / 3.0)
        } else {
            0.0
        }
    }
}

/// 7,300 N puts about 700 kg on the 1000 kg cell. Those readings are thrust:
/// the station dropped every reading from 600 kg on as a fault (to-do 227).
#[test]
fn a_700_kg_reading_of_the_1000_kg_cell_is_kept() {
    let peak_n = 7_300.0;
    let (k1k, k50, truth) = burn(&STAND, profile(peak_n));
    let highest = k1k.iter().map(|p| p.1).fold(f64::MIN, f64::max);
    assert!((690.0..750.0).contains(&highest), "{highest}");
    let report = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    assert!(
        (report.peak_thrust_n - peak_n).abs() / peak_n < 0.04,
        "peak {} vs {peak_n}",
        report.peak_thrust_n
    );
    assert!(
        (report.total_impulse_ns - truth).abs() / truth < 0.02,
        "impulse {} vs {truth}",
        report.total_impulse_ns
    );
    assert!(!report.impulse_lower_bound);
    for code in ["kg1000_clamp", "kg1000_above_rating"] {
        assert!(
            report.quality_flags.iter().all(|f| f.code != code),
            "{:?}",
            report.quality_flags
        );
    }
}

/// The recording stops 2 s into the burn with about 700 kg on the cell. The
/// report covers those 2 s, no more: no reading is held on to T+12 s, and the
/// zero is the cell's level before the fire, not the load at the end.
#[test]
fn a_recording_that_ends_in_the_burn_gives_at_least_values() {
    let peak_n = 7_300.0;
    let (k1k, k50, _) = burn(&STAND, profile(peak_n));
    let cut = |v: &[(f64, f64)]| -> Vec<(f64, f64)> {
        v.iter().copied().filter(|p| p.0 <= 2.0).collect()
    };
    let (_, _, whole) = burn(&STAND, profile(peak_n));
    // The impulse of the first 2 s alone.
    let profile = profile(peak_n);
    let first_2s: f64 = (0..4000).map(|i| profile(i as f64 * 0.0005) * 0.0005).sum();
    assert!(first_2s < 0.5 * whole);
    let report = compute(&inputs_of(&cut(&k1k), &cut(&k50)), meta()).unwrap();
    assert!(report.impulse_lower_bound);
    assert!(
        report.total_impulse_ns <= first_2s * 1.02 && report.total_impulse_ns >= first_2s * 0.9,
        "impulse {} vs {first_2s} recorded",
        report.total_impulse_ns
    );
    assert!(
        (report.peak_thrust_n - peak_n).abs() / peak_n < 0.04,
        "{}",
        report.peak_thrust_n
    );
    assert!(report.burn_end_s <= 2.05, "{}", report.burn_end_s);
    assert_eq!(report.fill_after_kg, None);
    assert_eq!(report.isp_s, None);
}

/// Readings above the cell's rated load are left out and named: with the
/// rating set to 650 kg, the 700 kg readings of the same burn go, the report
/// says how many and how high, and the impulse and peak are lower bounds. The
/// HTFP's cell has its own rating.
#[test]
fn readings_above_the_rated_load_are_left_out_with_the_reason() {
    let (k1k, k50, truth) = burn(&STAND, profile(7_300.0));
    let mut inputs = inputs_of(&k1k, &k50);
    inputs.kg1000_rated_kg = Some(1_000.0);
    let kept = compute(&inputs, meta()).unwrap();
    assert!((kept.total_impulse_ns - truth).abs() / truth < 0.02);
    assert!(
        kept.quality_flags
            .iter()
            .all(|f| f.code != "kg1000_above_rating")
    );

    inputs.kg1000_rated_kg = Some(650.0);
    let cut = compute(&inputs, meta()).unwrap();
    let flag = cut
        .quality_flags
        .iter()
        .find(|f| f.code == "kg1000_above_rating")
        .expect("named");
    assert_eq!(flag.severity, "bad");
    assert!(flag.message.contains("rated 650 kg"), "{}", flag.message);
    assert!(flag.message.contains("lower bounds"), "{}", flag.message);
    assert!(cut.impulse_lower_bound);
    assert!(cut.flags.contains(&"kg1000_above_rating".to_string()));
    assert!(cut.total_impulse_ns < kept.total_impulse_ns);

    // The HTFP's rating applies to the HTFP's readings only.
    assert_eq!(inputs.kg1000_rating(Source::DaqSd), Some(650.0));
    assert_eq!(inputs.kg1000_rating(Source::GsTelemetry), Some(650.0));
    inputs.htfp_kg1000_rated_kg = Some(900.0);
    assert_eq!(inputs.kg1000_rating(Source::HtfpSd), Some(900.0));
    assert_eq!(inputs.kg1000_rating(Source::HtfpLive), Some(900.0));
}

/// The station's parameters give both ratings; a changed parameter is used.
#[test]
fn the_ratings_are_the_station_parameters() {
    use crate::station_parameters as sp;
    sp::reset_for_test();
    let mut inputs = Inputs::default();
    assert_eq!(inputs.kg1000_rated_kg, None);
    inputs.set_station_ratings();
    assert_eq!(inputs.kg1000_rated_kg, Some(1_000.0));
    assert_eq!(inputs.htfp_kg1000_rated_kg, Some(1_000.0));
    sp::set_for_test(sp::KG1000_RATED_KG, 1_500.0);
    inputs.set_station_ratings();
    assert_eq!(inputs.kg1000_rated_kg, Some(1_500.0));
    assert_eq!(inputs.htfp_kg1000_rated_kg, Some(1_000.0));
    sp::reset_for_test();
}

/// Converter-end markers are still no reading: a 0.3 s stretch of +Inf in the
/// burn is a gap, not thrust, whatever the rating.
#[test]
fn saturated_readings_are_still_gaps() {
    let (k1k, k50, _) = burn(&STAND, profile(7_300.0));
    let marked: Vec<(f64, f64)> = k1k
        .iter()
        .map(|&(t, v)| {
            (
                t,
                if (1.0..1.3).contains(&t) {
                    f64::INFINITY
                } else {
                    v
                },
            )
        })
        .collect();
    let report = compute(&inputs_of(&marked, &k50), meta()).unwrap();
    assert!(report.impulse_lower_bound);
    assert!(
        report
            .quality_flags
            .iter()
            .any(|f| f.code == "kg1000_over_range")
    );
    assert!(report.total_impulse_ns.is_finite());
}

/// The cut-off report says so first, names what is missing, and gives
/// nothing that needs the end of the burn.
#[test]
fn a_cut_off_report_says_so_first() {
    let (k1k, k50, _) = burn(&STAND, profile(7_300.0));
    let cut = |v: &[(f64, f64)]| -> Vec<(f64, f64)> {
        v.iter().copied().filter(|p| p.0 <= 2.0).collect()
    };
    let report = compute(&inputs_of(&cut(&k1k), &cut(&k50)), meta()).unwrap();
    let why = report.incomplete.as_deref().expect("incomplete");
    assert!(why.starts_with("Not the whole burn was recorded"), "{why}");
    assert!(why.contains("1000 kg cell's last reading"), "{why}");
    assert_eq!(report.quality_flags[0].code, INCOMPLETE);
    assert_eq!(report.quality_flags[0].severity, "bad");
    let phases = report.phases.as_ref().unwrap();
    assert_eq!(phases.burnout_s, None);
    assert!(phases.markers.iter().all(|m| m.kind != "burnout"));
    assert_eq!(report.propellant_consumed_kg, None);
    assert_eq!(report.tank_psi_end, None);
    // The curve stops at the last reading, without going to zero.
    let last = report.curve.last().unwrap();
    assert!(last[1] > 5_000.0, "{last:?}");
    // The whole recording of the same burn is complete.
    let whole = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    assert!(whole.incomplete.is_none());
    assert!(whole.quality_flags.iter().all(|f| f.code != INCOMPLETE));
    assert!(whole.fill_after_kg.is_some());
}
