//! The 1000 kg load including the KG50 unloading: one definition shared by
//! the live derived row, its recording, the motor export and (with the
//! post-burn corrections described in docs/integration/htfp-live-ingest.md)
//! the burn report.
//!
//! The rocket hangs from the 50 kg cell, which is tared with the empty rocket
//! hanging before fill, so before ignition KG50 reads the loaded propellant
//! (about +5 to +8.5 kg). Thrust first unloads KG50 (down to its zero-load
//! plateau, minus the hanging rocket weight) and only then presses KG1000.
//! The load on the stand is therefore
//!
//! ```text
//! load_kg = KG1000 + max(0, KG50_ref - KG50)
//! KG50_ref = median KG50 over [T0 - 3.0 s, T0 - 0.2 s]   from T0 - 0.2 s to T0 + 20 s
//!          = 0 (the tared KG50 zero)                     otherwise
//! ```
//!
//! With the tared reference the term is `max(0, -KG50)`: KG50 below its tare.
//! Inside a fire window the pre-ignition reference also counts the
//! propellant part of the unloading, which `max(0, -KG50)` would miss.
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

/// The derived row (sender: the board that sent the cells).
pub const DERIVED_DATA_TYPE: &str = "LOADCELL_THRUST_LOAD_KG";
/// KG50 reference window, relative to T0: the burn report's `pre_window`
/// (`burn_report/thrust.rs` is shared verbatim with the UI's offline review,
/// so it keeps its literal; a test holds the two equal).
pub const REFERENCE_WINDOW_MS: (i64, i64) = (-3_000, -200);
/// The fire window ends with the DAQ launch file, at T0 + 20 s.
pub const FIRE_WINDOW_END_MS: i64 = 20_000;
/// A KG1000 sample pairs with the newest KG50 sample at most this old.
pub const PAIR_MAX_AGE_MS: i64 = 250;
/// Fewer reference samples than this: use the newest KG50 before the window end.
const MIN_REFERENCE_SAMPLES: usize = 5;
/// KG50 history kept for the reference (more than one countdown).
const HISTORY_MS: i64 = 30_000;

/// The shared formula.
pub fn load_kg(kg1000: f64, kg50: f64, kg50_ref: f64) -> f64 {
    kg1000 + (kg50_ref - kg50).max(0.0)
}

/// True when `t_ms` lies in the window that uses the pre-ignition reference.
pub fn in_fire_window(t_ms: i64, t0_ms: i64) -> bool {
    t_ms >= t0_ms + REFERENCE_WINDOW_MS.1 && t_ms <= t0_ms + FIRE_WINDOW_END_MS
}

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(f64::total_cmp);
    let n = xs.len();
    Some(if n % 2 == 1 {
        xs[n / 2]
    } else {
        0.5 * (xs[n / 2 - 1] + xs[n / 2])
    })
}

/// The pre-ignition KG50 reference for T0 from `(t_ms, kg)` samples: the
/// median in the reference window; with fewer than five there, the newest
/// sample before the window end; with none, 0 (the tare).
pub fn reference_kg(kg50: impl IntoIterator<Item = (i64, f64)>, t0_ms: i64) -> f64 {
    let (from, to) = (t0_ms + REFERENCE_WINDOW_MS.0, t0_ms + REFERENCE_WINDOW_MS.1);
    let mut inside = Vec::new();
    let mut newest_before: Option<(i64, f64)> = None;
    for (t, v) in kg50 {
        if !v.is_finite() || t > to {
            continue;
        }
        if t >= from {
            inside.push(v);
        }
        if newest_before.is_none_or(|(nt, _)| t >= nt) {
            newest_before = Some((t, v));
        }
    }
    if inside.len() >= MIN_REFERENCE_SAMPLES {
        return median(inside).unwrap_or(0.0);
    }
    newest_before.map_or(0.0, |(_, v)| v)
}

/// Live state of one sender's cells.
#[derive(Default)]
pub struct Live {
    kg50: VecDeque<(i64, f64)>,
    /// (T0, reference) frozen at the first KG1000 sample of the fire window.
    frozen: Option<(i64, f64)>,
}

impl Live {
    pub fn observe_kg50(&mut self, t_ms: i64, kg: f32) {
        if !kg.is_finite() {
            return;
        }
        if self.kg50.back().is_some_and(|(t, _)| t_ms < *t) {
            // Out of order (a resend): keep the history sorted.
            self.kg50.clear();
            self.frozen = None;
        }
        self.kg50.push_back((t_ms, f64::from(kg)));
        while self
            .kg50
            .front()
            .is_some_and(|(t, _)| t_ms - *t > HISTORY_MS)
        {
            self.kg50.pop_front();
        }
    }

    /// The load for a KG1000 sample, or None without a KG50 sample within
    /// [`PAIR_MAX_AGE_MS`] (a missing or railed KG50 makes the load invalid).
    pub fn load(&mut self, t_ms: i64, kg1000: f32, t0_ms: Option<i64>) -> Option<f32> {
        if !kg1000.is_finite() {
            return None;
        }
        let (kg50_t, kg50) = self.kg50.iter().rev().find(|(t, _)| *t <= t_ms).copied()?;
        if t_ms - kg50_t > PAIR_MAX_AGE_MS {
            return None;
        }
        let reference = match t0_ms {
            Some(t0) if in_fire_window(t_ms, t0) => match self.frozen {
                Some((frozen_t0, value)) if frozen_t0 == t0 => value,
                _ => {
                    let value = reference_kg(self.kg50.iter().copied(), t0);
                    self.frozen = Some((t0, value));
                    value
                }
            },
            _ => {
                self.frozen = None;
                0.0
            }
        };
        Some(load_kg(f64::from(kg1000), kg50, reference) as f32)
    }
}

static LIVE: OnceLock<Mutex<HashMap<String, Live>>> = OnceLock::new();

/// Live tracker of `sender`.
pub fn with_live<R>(sender: &str, f: impl FnOnce(&mut Live) -> R) -> R {
    let mut map = LIVE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !map.contains_key(sender) && map.len() >= 16 {
        map.clear();
    }
    f(map.entry(sender.to_string()).or_default())
}

/// `(t_ms, load_kg)` for every KG1000 sample, pairing each with the newest
/// KG50 at most [`PAIR_MAX_AGE_MS`] older (recorded or SD data, sorted or not).
pub fn series(kg1000: &[(i64, f64)], kg50: &[(i64, f64)], t0_ms: Option<i64>) -> Vec<(i64, f64)> {
    let mut kg50: Vec<(i64, f64)> = kg50
        .iter()
        .copied()
        .filter(|(_, v)| v.is_finite())
        .collect();
    kg50.sort_by_key(|(t, _)| *t);
    let reference = t0_ms.map(|t0| reference_kg(kg50.iter().copied(), t0));
    let mut kg1000: Vec<(i64, f64)> = kg1000.to_vec();
    kg1000.sort_by_key(|(t, _)| *t);
    let mut out = Vec::with_capacity(kg1000.len());
    let mut j = 0usize;
    for (t, f) in kg1000 {
        if !f.is_finite() {
            continue;
        }
        while j + 1 < kg50.len() && kg50[j + 1].0 <= t {
            j += 1;
        }
        let Some(&(rt, r)) = kg50.get(j).filter(|(rt, _)| *rt <= t) else {
            continue;
        };
        if t - rt > PAIR_MAX_AGE_MS {
            continue;
        }
        let reference = match (t0_ms, reference) {
            (Some(t0), Some(value)) if in_fire_window(t, t0) => value,
            _ => 0.0,
        };
        out.push((t, load_kg(f, r, reference)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tared_reference_counts_kg50_below_its_tare() {
        assert_eq!(load_kg(10.0, -4.0, 0.0), 14.0);
        assert_eq!(load_kg(10.0, 3.0, 0.0), 10.0);
    }

    #[test]
    fn fire_reference_counts_the_propellant_part_of_the_unloading() {
        // Hanging with 8 kg of propellant; thrust unloads KG50 to -30 kg.
        let t0 = 100_000;
        let mut live = Live::default();
        for i in 0..80 {
            live.observe_kg50(t0 - 4_000 + i * 50, 8.0);
        }
        // Before the window the tare is the reference: no unloading term.
        assert_eq!(live.load(t0 - 1_000, 0.0, Some(t0)), Some(0.0));
        live.observe_kg50(t0 + 500, -30.0);
        assert_eq!(live.load(t0 + 510, 120.0, Some(t0)), Some(158.0));
        // After the window it reverts to the tare: 30 kg below it.
        live.observe_kg50(t0 + 20_500, -30.0);
        assert_eq!(live.load(t0 + 20_510, 0.0, Some(t0)), Some(30.0));
        // Without a launch clock the tare applies.
        assert_eq!(live.load(t0 + 20_510, 0.0, None), Some(30.0));
    }

    #[test]
    fn missing_or_stale_kg50_makes_the_load_invalid() {
        let mut live = Live::default();
        assert_eq!(live.load(1_000, 5.0, None), None);
        live.observe_kg50(1_000, 0.0);
        assert_eq!(live.load(1_000 + PAIR_MAX_AGE_MS + 1, 5.0, None), None);
        assert_eq!(live.load(1_100, f32::NAN, None), None);
    }

    #[test]
    fn reference_falls_back_to_the_newest_sample_then_the_tare() {
        let t0 = 10_000;
        assert_eq!(reference_kg([(t0 - 9_000, 6.0)], t0), 6.0);
        assert_eq!(reference_kg(std::iter::empty(), t0), 0.0);
        // A sample after the window end never enters the reference.
        assert_eq!(reference_kg([(t0, 1.0)], t0), 0.0);
        let window: Vec<_> = (0..9).map(|i| (t0 - 2_500 + i * 100, i as f64)).collect();
        assert_eq!(reference_kg(window, t0), 4.0);
    }

    #[test]
    fn reference_window_is_the_burn_report_pre_window() {
        let pre = crate::burn_report::thrust::Config::default().pre_window;
        assert_eq!(
            (
                REFERENCE_WINDOW_MS.0 as f64 / 1000.0,
                REFERENCE_WINDOW_MS.1 as f64 / 1000.0
            ),
            pre
        );
    }

    #[test]
    fn series_matches_live() {
        let t0 = 50_000;
        let kg50: Vec<(i64, f64)> = (0..600)
            .map(|i| (t0 - 5_000 + i * 50, if i < 100 { 7.5 } else { -20.0 }))
            .collect();
        let kg1000: Vec<(i64, f64)> = (0..1500).map(|i| (t0 - 5_000 + i * 20, 50.0)).collect();
        let offline = series(&kg1000, &kg50, Some(t0));
        let mut live = Live::default();
        let mut j = 0;
        for (t, f) in &kg1000 {
            while j < kg50.len() && kg50[j].0 <= *t {
                live.observe_kg50(kg50[j].0, kg50[j].1 as f32);
                j += 1;
            }
            let value = live.load(*t, *f as f32, Some(t0));
            let expected = offline
                .iter()
                .find(|(ot, _)| ot == t)
                .map(|(_, v)| *v as f32);
            assert_eq!(value, expected, "t={t}");
        }
    }
}
