//! The KG1000 reading screen on made-up readings shaped on the recorded
//! fires (scripts/burn_outlier_evidence.py): a fast real rise with the
//! stand's ringing is kept, spikes, clamp bursts and snap-back jumps are
//! dropped, readings held above the rating make lower bounds.
use super::kg1000_range_tests::{STAND, inputs_of, meta, profile};
use super::tests::burn;
use super::thrust::{self, Config, PERSIST_SAMPLES, Screen};
use super::*;

/// Deterministic noise in -1..1.
fn noise(i: usize) -> f64 {
    let x = (i as f64 * 12.9898).sin() * 43_758.545_3;
    2.0 * (x - x.floor()) - 1.0
}

/// A burn sampled at `hz` (s, kg): rest at 0 kg (noise 0.45 kg), ignition at
/// 0.133 s rising to 380 kg in 9 ms (12-13: about 1.4 MN/s), the stand ringing
/// at 70 Hz by 15 % of the load, a fall to 150 kg by 6 s and to 0 by 6.5 s.
fn fire(hz: f64) -> Vec<(f64, f64)> {
    let n = (9.0 * hz) as usize;
    (0..n)
        .map(|i| {
            let t = -1.0 + i as f64 / hz;
            let load = if t < 0.133 {
                0.0
            } else if t < 0.142 {
                380.0 * (t - 0.133) / 0.009
            } else if t < 6.0 {
                380.0 - 230.0 * (t - 0.142) / 5.858
            } else if t < 6.5 {
                150.0 * (6.5 - t) / 0.5
            } else {
                0.0
            };
            let ring = if t > 0.142 {
                0.15 * load * (t * 70.0 * std::f64::consts::TAU).sin()
            } else {
                0.0
            };
            (
                t,
                load + ring + 0.45 * noise(i) + 0.03 * load * noise(i + 7),
            )
        })
        .collect()
}

fn screen(raw: &[(f64, f64)]) -> Screen {
    thrust::screen_kg1000(raw, &Config::default())
}

fn reasons(s: &Screen) -> Vec<(f64, &'static str)> {
    s.dropped.iter().map(|d| (d.0, d.2)).collect()
}

#[test]
fn a_fast_real_rise_the_stands_ringing_and_noise_are_kept() {
    for hz in [1_000.0, 200.0, 40.0] {
        let raw = fire(hz);
        let s = screen(&raw);
        assert!(s.dropped.is_empty(), "{hz} Hz: {:?}", reasons(&s));
        assert_eq!(s.good.len(), raw.len());
    }
}

#[test]
fn a_step_at_telemetry_rate_and_a_change_held_for_4_readings_are_kept() {
    // 40 Hz: 0 to 300 kg from one reading to the next, then held.
    let step: Vec<(f64, f64)> = (0..80)
        .map(|i| (i as f64 / 40.0, if i < 40 { 0.0 } else { 300.0 }))
        .collect();
    assert!(screen(&step).dropped.is_empty());
    // A level 200 kg higher for exactly PERSIST_SAMPLES readings: real.
    let held: Vec<(f64, f64)> = (0..60)
        .map(|i| {
            let up = (30..30 + PERSIST_SAMPLES).contains(&i);
            (i as f64 / 1000.0, if up { 500.0 } else { 300.0 })
        })
        .collect();
    assert!(
        screen(&held).dropped.is_empty(),
        "{:?}",
        reasons(&screen(&held))
    );
}

#[test]
fn spikes_and_snap_back_jumps_are_dropped() {
    let mut raw = fire(1_000.0);
    let at = |t: f64| ((t + 1.0) * 1000.0).round() as usize;
    // 12-13: a 671 kg reading among 290 kg ones.
    raw[at(1.0)].1 = 671.0;
    // 11-16: readings of 2 and 6 kg in the middle of the burn, a burst of 3.
    for (k, v) in [2.0, 6.0, 4.0].into_iter().enumerate() {
        raw[at(2.5) + k].1 = v;
    }
    let s = screen(&raw);
    let got: Vec<usize> = s.dropped.iter().map(|d| at(d.0)).collect();
    assert_eq!(got, vec![at(1.0), at(2.5), at(2.5) + 1, at(2.5) + 2]);
    assert!(s.dropped.iter().all(|d| d.2 == "spike"));
    // The same at telemetry rate: one reading out of 40 Hz.
    let mut slow = fire(40.0);
    slow[120].1 = 924.0;
    let s = screen(&slow);
    assert_eq!(reasons(&s), vec![(slow[120].0, "spike")]);
}

#[test]
fn readings_next_to_an_impossible_one_are_dropped_within_2_places_only() {
    for hz in [1_000.0, 40.0] {
        let mut raw = fire(hz);
        let i = (1.4 * hz) as usize; // 0.4 s
        raw[i].1 = -255.0;
        let s = screen(&raw);
        assert_eq!(s.count("rail"), 1);
        assert_eq!(
            s.count("near_rail"),
            2 * thrust::RAIL_NEIGHBOURS,
            "{hz} Hz: {:?}",
            reasons(&s)
        );
        let near: Vec<f64> = (i - 2..=i + 2)
            .filter(|&k| k != i)
            .map(|k| raw[k].0)
            .collect();
        assert!(
            s.dropped
                .iter()
                .filter(|d| d.2 == "near_rail")
                .all(|d| near.contains(&d.0))
        );
    }
}

/// The report: clamp bursts above the rating are dropped and make no lower
/// bound; a long stretch pinned at one value neither; readings held above
/// the rating do (`readings_above_the_rated_load_are_left_out_with_the_reason`).
#[test]
fn clamp_bursts_and_a_pinned_clamp_make_no_lower_bound() {
    let (k1k, k50, truth) = burn(&STAND, profile(3_000.0));
    let clamp = 1_725.996_826_171_875;
    let at = |t: f64| k1k.iter().position(|p| p.0 >= t).unwrap();
    let mut bursts = k1k.clone();
    for (start, len) in [(1.0, 1), (1.5, 2), (2.0, 3)] {
        for k in 0..len {
            bursts[at(start) + k].1 = clamp;
        }
    }
    let mut pinned = k1k.clone();
    for k in 0..20 {
        pinned[at(2.5) + k].1 = clamp;
    }
    for raw in [bursts, pinned] {
        let mut inputs = inputs_of(&raw, &k50);
        inputs.kg1000_rated_kg = Some(1_000.0);
        let report = compute(&inputs, meta()).unwrap();
        assert!(!report.impulse_lower_bound, "{:?}", report.flags);
        assert!(report.flags.iter().all(|f| f != "kg1000_above_rating"));
        assert!(report.flags.contains(&"kg1000_clamp".to_string()));
        assert!((report.total_impulse_ns - truth).abs() / truth < 0.03);
    }
}

/// Spikes in the burn are named in the report.
#[test]
fn spikes_in_the_burn_are_named() {
    let (mut k1k, k50, truth) = burn(&STAND, profile(3_000.0));
    let i = k1k.iter().position(|p| p.0 >= 1.2).unwrap();
    k1k[i].1 = 900.0;
    let report = compute(&inputs_of(&k1k, &k50), meta()).unwrap();
    let flag = report
        .quality_flags
        .iter()
        .find(|f| f.code == "kg1000_spikes")
        .expect("named");
    assert!(
        flag.message.starts_with("1 KG1000 reading(s)"),
        "{}",
        flag.message
    );
    assert!((report.total_impulse_ns - truth).abs() / truth < 0.02);
    assert!(!report.impulse_lower_bound);
}

/// The spike test's share and floor are the station's parameters.
#[test]
fn the_spike_test_follows_the_station_parameters() {
    use crate::station_parameters as sp;
    sp::reset_for_test();
    let mut inputs = Inputs::default();
    inputs.set_station_ratings();
    let cfg = inputs.thrust_config();
    assert_eq!((cfg.spike_ratio, cfg.spike_floor_kg), (0.5, 50.0));
    assert_eq!(cfg.kg1000_valid.1, f64::INFINITY);
    sp::set_for_test(sp::KG1000_SPIKE_RATIO, 1.5);
    sp::set_for_test(sp::KG1000_SPIKE_FLOOR_KG, 100.0);
    inputs.set_station_ratings();
    let cfg = inputs.thrust_config();
    assert_eq!((cfg.spike_ratio, cfg.spike_floor_kg), (1.5, 100.0));
    sp::reset_for_test();
    // A 924 kg reading among 300 kg ones is no spike at share 3.
    let mut slow = fire(40.0);
    slow[120].1 = 924.0;
    let loose = Config {
        spike_ratio: 3.0,
        ..Config::default()
    };
    assert!(thrust::screen_kg1000(&slow, &loose).dropped.is_empty());
}
