//! Thrust from the stand load cells, including the KG50 unloading
//! (docs/apogee-planner.md section 7; the Python reference is
//! `tools/flight_profile/extract_thrust.py`).
//!
//! The rocket hangs from the 50 kg fill cell (KG50). Thrust first unloads
//! KG50; once it exceeds the hanging weight the rocket lifts, closes the gap
//! and presses the 1000 kg thrust cell (KG1000). With `R(t)` the KG50
//! reading, `R_pre` its pre-ignition value, `R_post` its settled post-burn
//! value and `F(t)` the KG1000 reading (kg):
//!
//! ```text
//! thrust(t) = g * (F(t) + (R_pre - R(t)) - burned(t)),  burned(t) = (R_pre - R_post) * impulse fraction(t)
//! ```
//!
//! Only KG50 differences enter (its tare does not matter, its slope does).
//! Times are seconds from the ignition reference (main valve open).
//!
//! **No KG50** (no KG50 sample at all in the window: an HTFP without a
//! calibrated 50 kg cell, `kg50_absent`): the KG50 terms are zero and
//! `thrust(t) = g * F(t)` with the same KG1000 baseline as above;
//! [`Thrust::kg50_absent`] says so and the KG50 levels are 0 (not readings).
//!
//! **KG1000 height**: a reading counts up to the cell's rated load. Above it
//! the reading is not trusted and is handled like a rail (left out, its
//! neighbours too, the curve bridged). [`Config::default`] uses the
//! station's default rating, [`KG1000_RATED_DEFAULT_KG`]; GroundStation26's
//! report passes the configured ratings (`burn_report::Inputs::kg1000_rating`,
//! the station parameters `kg1000_rated_kg` and `htfp_kg1000_rated_kg`) by
//! marking a reading above its cell's rating +∞ and taking away the upper
//! end. Readings at the ends of the converter's range arrive as over-range
//! markers and never get here.
//!
//! **Data that ends during the burn**: no cell has a value after its last
//! reading. When the 1000 kg cell still carries load at its last reading
//! (or, without one, the thrust is still above 5 % of its peak there), the
//! curve stops at that reading without going to zero, the KG1000 zero comes
//! from before the fire, the KG50 level after the burn is not measured, and
//! [`Thrust::incomplete`] says what is missing: the impulse, the burn time
//! and the peak are then "at least".
use serde::{Deserialize, Serialize};

pub(crate) const G: f64 = 9.80665;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Flag {
    pub code: String,
    /// `info`, `warn` or `bad`.
    pub severity: String,
    pub message: String,
}

impl Flag {
    pub(crate) fn new(code: &str, severity: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            severity: severity.into(),
            message: message.into(),
        }
    }
}

/// The 1000 kg cell's rated load when nothing else is known (kg): the
/// station parameters' default.
pub(crate) const KG1000_RATED_DEFAULT_KG: f64 = 1000.0;

/// The spike test's window: a reading and its 3 neighbours on each side.
/// A change that holds for [`PERSIST_SAMPLES`] readings moves the median, so
/// it is kept however fast it is; a burst of fewer readings that returns is
/// a spike. Evidence (GroundStation26 `scripts/burn_outlier_evidence.py`,
/// the fires of 10-31, 11-16 and 12-13): every bad reading came alone or in
/// bursts of at most 3 (DAQ SD 1 kHz and telemetry 40 Hz alike), and the
/// fastest real edge, the 12-13 ignition (0 to 380 kg in 9 ms at 1 kHz, about
/// 1.4 MN/s), rises monotonically, which a centred median follows exactly.
pub(crate) const SPIKE_WINDOW: usize = 7;
/// Readings a change must hold for to be real (half the window, plus one).
pub(crate) const PERSIST_SAMPLES: usize = SPIKE_WINDOW / 2 + 1;
/// Default of `kg1000_spike_ratio`. Evidence: on the 12-13 fire (1 kHz) every
/// reading after the ignition shock lies within 0.43 of its median's load
/// (99.9 % within 0.38), the stand's ringing included; the bad readings of
/// 11-16 and 12-13 lie 0.61 to 3.7 away (a 671 kg reading among 290 kg ones,
/// 2 and 6 kg ones mid-burn, 847 and 924 kg ones among 180-310 kg). 0.5 sits
/// between them. The old fixed rule (40 kg or 35 %) dropped real ringing.
pub(crate) const SPIKE_RATIO_DEFAULT: f64 = 0.5;
/// Default of `kg1000_spike_floor_kg`: near zero load a reading counts as a
/// spike only beyond 0.5 x 50 = 25 kg (the cell's noise at rest was 0.1 to
/// 0.45 kg on the recorded fires; the stand's ringing at low load stays
/// within that share of 50 kg).
pub(crate) const SPIKE_FLOOR_DEFAULT_KG: f64 = 50.0;
/// Readings this many places or fewer from a rail or clamp (in the cell's
/// own sequence) are not trusted. Evidence: on 12-13 (1 kHz) the readings
/// disturbed around the two impossible ones (-256 and -232 kg: 524, 398, 517,
/// 157, 438 kg among 220-360 kg) lie 1 or 2 readings from them, the 671 kg one
/// 3 readings away is a spike the spike test drops; on 11-16 (40 Hz) the open
/// lead's garbage (6 to 28 kg mid-burn) lies 1 or 2 readings from clamp
/// readings, while readings 3 away (281 kg at 0.891 s, 205 kg at 1.051 s) fit
/// their neighbours. The old 60 ms took the whole 12-13 ignition rise (124
/// readings) out at 1 kHz.
pub(crate) const RAIL_NEIGHBOURS: usize = 2;

/// A valve that opened without a burn.
pub(crate) const NO_THRUST: &str = "no thrust in the window";

#[derive(Clone, Debug)]
pub(crate) struct Config {
    /// Grid step of the binned, smoothed curve (s).
    pub dt: f64,
    /// KG1000 readings outside this range are rails/clamps/open lead (kg).
    /// The thrust cell is only pressed: far below its rest it is no reading;
    /// above its rated load it is not trusted (see the module notes).
    pub kg1000_valid: (f64, f64),
    /// A KG1000 reading is a spike when it is further than this share of
    /// its 7-sample median (at least of `spike_floor_kg`) from that median
    /// (station parameter `kg1000_spike_ratio`, [`SPIKE_RATIO_DEFAULT`]).
    pub spike_ratio: f64,
    /// The load the spike test measures the share of at least (kg; station
    /// parameter `kg1000_spike_floor_kg`, [`SPIKE_FLOOR_DEFAULT_KG`]).
    pub spike_floor_kg: f64,
    /// Assumed ignition delay after the reference and the startup ramp used
    /// to bridge a KG1000 that is not readable at the start (s).
    pub ignition_delay_s: f64,
    pub startup_ramp_s: f64,
    pub pre_window: (f64, f64),
    pub post_window: (f64, f64),
    pub kg1000_baseline_window: (f64, f64),
    /// End of the analysed window (s).
    pub end_s: f64,
    /// Scale on the KG50 term (1 = the recorded KG50 calibration).
    pub kg50_scale: f64,
    /// Spans of KG1000 readings marked unreliable for this fire (s; the fire
    /// archive's marks, `marks.rs`): left out as `marked`.
    pub marked_kg1000: Vec<(f64, f64)>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dt: 0.05,
            kg1000_valid: (-50.0, KG1000_RATED_DEFAULT_KG),
            spike_ratio: SPIKE_RATIO_DEFAULT,
            spike_floor_kg: SPIKE_FLOOR_DEFAULT_KG,
            ignition_delay_s: 0.10,
            startup_ramp_s: 0.20,
            pre_window: (-3.0, -0.2),
            post_window: (12.0, 20.0),
            kg1000_baseline_window: (7.0, 11.0),
            end_s: 12.0,
            kg50_scale: 1.0,
            marked_kg1000: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thrust {
    /// (t s, thrust N), starting and ending at zero.
    pub curve: Vec<(f64, f64)>,
    pub total_impulse_ns: f64,
    pub peak_thrust_n: f64,
    pub t_peak_s: f64,
    /// Time above 5 % of peak.
    pub burn_time_s: f64,
    pub burn_end_s: f64,
    pub average_thrust_n: f64,
    /// Impulse of the KG1000 term alone, of the part of it that bridges an
    /// unreadable start, and of the KG50 unloading term.
    pub kg1000_impulse_ns: f64,
    pub startup_fill_impulse_ns: f64,
    pub kg50_term_ns: f64,
    pub impulse_sigma_ns: f64,
    pub kg50_pre_kg: f64,
    pub kg50_post_kg: f64,
    /// No KG50 samples: thrust is the KG1000 term alone and the KG50 levels
    /// (`kg50_pre_kg`, `kg50_post_kg`, `kg50_plateau_kg`) are 0, not readings.
    #[serde(default)]
    pub kg50_absent: bool,
    pub kg50_plateau_kg: f64,
    /// KG50 reached a flat zero-load plateau (the rocket lifted off it).
    pub lifted: bool,
    pub lift_off_s: Option<f64>,
    pub drop_back_s: Option<f64>,
    pub flags: Vec<Flag>,
    /// What the recording lacks of the burn, one sentence each; empty when it
    /// holds all of it. Impulse, burn time and peak are lower bounds then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<String>,
    /// The KG50 level after the burn was not recorded: `kg50_post_kg` is no
    /// reading and nothing derived from it holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kg50_post_unmeasured: bool,
    /// KG1000 readings the screen would have kept that were left out because
    /// they lie in a span marked unreliable ([`Config::marked_kg1000`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kg1000_marked: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// A load still on a cell at its last reading (kg over its zero), and the
/// share of the peak thrust that still counts as burning at the end.
const LOAD_ON_KG: f64 = 20.0;
const BURNING_SHARE: f64 = 0.05;
/// The level at a cell's last reading: the median of this last stretch (s).
const LAST_LEVEL_S: f64 = 0.25;

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let n = xs.len();
    Some(if n % 2 == 1 {
        xs[n / 2]
    } else {
        0.5 * (xs[n / 2 - 1] + xs[n / 2])
    })
}

fn in_window(series: &[(f64, f64)], w: (f64, f64)) -> Vec<f64> {
    series
        .iter()
        .filter(|(t, _)| *t >= w.0 && *t <= w.1)
        .map(|(_, v)| *v)
        .collect()
}

fn rolling_median(series: &[(f64, f64)], n: usize) -> Vec<(f64, f64)> {
    let h = n / 2;
    (0..series.len())
        .map(|i| {
            let lo = i.saturating_sub(h);
            let hi = (i + h + 1).min(series.len());
            (
                series[i].0,
                median(series[lo..hi].iter().map(|p| p.1).collect()).unwrap_or(series[i].1),
            )
        })
        .collect()
}

fn bins(series: &[(f64, f64)], dt: f64, w: (f64, f64)) -> Vec<(f64, f64)> {
    let mut map = std::collections::BTreeMap::<i64, (f64, usize)>::new();
    for (t, v) in series.iter().filter(|(t, _)| *t >= w.0 && *t <= w.1) {
        let e = map.entry((t / dt).round() as i64).or_insert((0.0, 0));
        e.0 += v;
        e.1 += 1;
    }
    map.into_iter()
        .map(|(k, (s, n))| (k as f64 * dt, s / n as f64))
        .collect()
}

fn interp(pts: &[(f64, f64)], t: f64) -> f64 {
    if pts.is_empty() {
        return 0.0;
    }
    if t <= pts[0].0 {
        return pts[0].1;
    }
    for w in pts.windows(2) {
        let ((a, va), (b, vb)) = (w[0], w[1]);
        if a <= t && t <= b {
            return if b > a {
                va + (vb - va) * (t - a) / (b - a)
            } else {
                va
            };
        }
    }
    pts[pts.len() - 1].1
}

fn moving_average(y: &[f64], n: usize) -> Vec<f64> {
    let h = n / 2;
    (0..y.len())
        .map(|i| {
            let lo = i.saturating_sub(h);
            let hi = (i + h + 1).min(y.len());
            y[lo..hi].iter().sum::<f64>() / (hi - lo) as f64
        })
        .collect()
}

fn trapz(curve: &[(f64, f64)]) -> f64 {
    curve
        .windows(2)
        .map(|w| (w[1].0 - w[0].0) * 0.5 * (w[0].1 + w[1].1))
        .sum()
}

fn max_gap(series: &[(f64, f64)], w: (f64, f64)) -> f64 {
    let ts: Vec<f64> = series
        .iter()
        .map(|p| p.0)
        .filter(|t| *t >= w.0 && *t <= w.1)
        .collect();
    let mut gap = if ts.is_empty() {
        w.1 - w.0
    } else {
        (ts[0] - w.0).max(w.1 - ts[ts.len() - 1])
    };
    for p in ts.windows(2) {
        gap = gap.max(p[1] - p[0]);
    }
    gap
}

/// The KG1000 readings the curve uses and the ones it leaves out, each with
/// its reason.
pub(crate) struct Screen {
    pub good: Vec<(f64, f64)>,
    /// (t s, kg, reason): `rail` (outside the valid range: below the cell's
    /// rest, or above its rating), `near_rail` (within [`RAIL_NEIGHBOURS`]
    /// readings of one), `spike` (a burst of fewer than [`PERSIST_SAMPLES`] readings off
    /// its median by more than `spike_ratio`), `marked` (in a span marked
    /// unreliable for this fire, [`Config::marked_kg1000`]; a reading is
    /// marked only when no other reason drops it, and it never makes its
    /// neighbours suspect).
    pub dropped: Vec<(f64, f64, &'static str)>,
}

impl Screen {
    pub(crate) fn count(&self, reason: &str) -> usize {
        self.dropped.iter().filter(|d| d.2 == reason).count()
    }
}

/// KG1000 samples marked trustworthy: inside the valid range, not next to a
/// rail (open lead / supply-dip clamp), not a spike that returns.
pub(crate) fn screen_kg1000(raw: &[(f64, f64)], cfg: &Config) -> Screen {
    let (lo, hi) = cfg.kg1000_valid;
    let ok = |v: f64| v > lo && v < hi;
    let rails: Vec<usize> = (0..raw.len()).filter(|&i| !ok(raw[i].1)).collect();
    let near_rail = |i: usize| {
        let at = rails.partition_point(|&r| r + RAIL_NEIGHBOURS < i);
        rails.get(at).is_some_and(|&r| r <= i + RAIL_NEIGHBOURS)
    };
    let mut dropped: Vec<(f64, f64, &'static str)> = rails
        .iter()
        .map(|&i| (raw[i].0, raw[i].1, "rail"))
        .collect();
    let valid: Vec<(usize, (f64, f64))> = raw
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, p)| ok(p.1))
        .collect();
    let series: Vec<(f64, f64)> = valid.iter().map(|p| p.1).collect();
    let medians = rolling_median(&series, SPIKE_WINDOW);
    let mut good = Vec::new();
    for (&(i, (t, v)), &(_, m)) in valid.iter().zip(&medians) {
        if near_rail(i) {
            dropped.push((t, v, "near_rail"));
        } else if (v - m).abs() > cfg.spike_ratio * m.abs().max(cfg.spike_floor_kg) {
            dropped.push((t, v, "spike"));
        } else if super::marks::marked(&cfg.marked_kg1000, t) {
            dropped.push((t, v, "marked"));
        } else {
            good.push((t, v));
        }
    }
    dropped.sort_by(|a, b| a.0.total_cmp(&b.0));
    Screen { good, dropped }
}

/// KG50's floor during the burn and how long it sat flat there: the mode of
/// the readings below the pre- and post-burn levels (1 kg bins) when it is held within ±1 kg for at least
/// half a second without a break and lies at the bottom of the readings,
/// else the 2nd percentile (no flat floor).
#[cfg(test)]
pub(crate) fn kg50_floor_for_test(series: &[(f64, f64)], pre: f64, post: f64) -> (f64, f64) {
    kg50_floor(series, pre, post)
}

fn kg50_floor(series: &[(f64, f64)], pre: f64, post: f64) -> (f64, f64) {
    // Below both the loaded and the burnt-out hanging levels.
    let below = pre.min(post) - 3.0;
    let low: Vec<f64> = series
        .iter()
        .filter(|(t, v)| *t >= 0.0 && *v < below)
        .map(|p| p.1)
        .collect();
    if low.is_empty() {
        return (pre, 0.0);
    }
    let mut counts = std::collections::BTreeMap::<i64, usize>::new();
    for v in &low {
        *counts.entry(v.floor() as i64).or_default() += 1;
    }
    let mode = counts
        .iter()
        .max_by_key(|(k, n)| (**n, -**k))
        .map(|(k, _)| *k)
        .unwrap_or(0);
    let centre = mode as f64 + 0.5;
    let level = median(
        low.iter()
            .copied()
            .filter(|v| (v - centre).abs() <= 1.5)
            .collect(),
    )
    .unwrap_or(centre);
    let (mut run, mut best, mut start) = (false, 0.0f64, 0.0);
    for (t, v) in series.iter().filter(|(t, _)| *t >= 0.0) {
        let inside = (v - level).abs() <= 1.0;
        if inside && !run {
            start = *t;
        }
        if inside {
            best = best.max(t - start);
        }
        run = inside;
    }
    let mut sorted = low;
    sorted.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| sorted[((sorted.len() - 1) as f64 * q) as usize];
    if best >= 0.5 && level <= p(0.10) + 2.0 {
        (level, best)
    } else {
        (p(0.02), 0.0)
    }
}

/// The thrust curve and its statistics from the two load cells.
pub(crate) fn extract(
    kg1000: &[(f64, f64)],
    kg50: &[(f64, f64)],
    cfg: &Config,
) -> Result<Thrust, String> {
    let dt = cfg.dt;
    let mut flags = Vec::new();
    let mut incomplete = Vec::new();

    // ---- KG1000 readings, and where the data ends
    let k1k_window: Vec<(f64, f64)> = kg1000
        .iter()
        .copied()
        .filter(|(t, _)| *t >= -1.0 && *t <= cfg.end_s)
        .collect();
    let screen = screen_kg1000(&k1k_window, cfg);
    let (railed, near) = (screen.count("rail"), screen.count("near_rail"));
    let kg1000_marked = screen.count("marked");
    let spikes: Vec<(f64, f64)> = screen
        .dropped
        .iter()
        .filter(|d| d.2 == "spike")
        .map(|d| (d.0, d.1))
        .collect();
    let good = screen.good;
    let zero_before = median(in_window(&good, (-1.0, cfg.pre_window.1)));
    // The last reading of the cell that carries the thrust: KG1000 when it
    // has readings in the burn, else KG50.
    let k1k_last = k1k_window.last().map(|p| p.0).filter(|t| *t >= 0.0);
    let kg50_last = kg50.last().map(|p| p.0);
    let data_end = k1k_last.or(kg50_last).unwrap_or(cfg.end_s);
    let end_s = cfg.end_s.min(data_end).max(0.0);
    // The 1000 kg cell still carries load at its last reading, before the
    // window of its zero after the burn: (time s, load kg).
    let kg1000_cut = k1k_last.and_then(|last| {
        let load =
            median(in_window(&good, (last - LAST_LEVEL_S, last)))? - zero_before.unwrap_or(0.0);
        (last < cfg.kg1000_baseline_window.0 && load > LOAD_ON_KG).then_some((last, load))
    });
    // No grid point lies after the last reading.
    let n = (end_s / dt + 1e-6).floor() as usize;
    let grid: Vec<f64> = (0..=n)
        .map(|i| (i as f64 * dt * 1000.0).round() / 1000.0)
        .collect();

    // ---- KG50 (none at all: the KG1000 term alone, the KG50 terms zero)
    let kg50_absent = kg50.is_empty();
    let pre = if kg50_absent {
        0.0
    } else {
        median(in_window(kg50, cfg.pre_window)).ok_or("no KG50 samples before ignition")?
    };
    // The level after the burn is not recorded when the data ends in it: all
    // of the fill reading is taken as burned, so the thrust is never put too
    // high.
    let kg50_post_unmeasured = !kg50_absent && kg1000_cut.is_some();
    let post = if kg50_absent {
        0.0
    } else if kg50_post_unmeasured {
        pre.min(0.0)
    } else {
        median(in_window(kg50, cfg.post_window))
            .or_else(|| {
                let last = kg50.last()?.0;
                median(in_window(kg50, (last - 2.0, last)))
            })
            .ok_or("no KG50 samples after the burn")?
    };
    let k50_window: Vec<(f64, f64)> = kg50
        .iter()
        .copied()
        .filter(|(t, _)| *t >= -1.0 && *t <= end_s)
        .collect();
    // The floor KG50 settles on: a flat zero-load plateau when the rocket
    // lifts (the most common low level), else the robust minimum.
    let floor_post = if kg50_post_unmeasured { pre } else { post };
    let (floor, flat_s) = kg50_floor(&rolling_median(&k50_window, 9), pre, floor_post);
    // Samples outside the physical range are supply-dip/ground spikes.
    let k50_clean: Vec<(f64, f64)> = k50_window
        .iter()
        .copied()
        .filter(|(_, v)| *v >= floor - 5.0 && *v <= pre + 5.0)
        .collect();
    let k50_med = rolling_median(&k50_clean, 5);
    let plateau = floor.min(pre);
    let k50_bins = bins(&k50_med, dt, (-1.0, end_s));
    let r: Vec<f64> = grid
        .iter()
        .map(|t| match kg50_last {
            // After its last reading the KG50 says nothing: no unloading.
            Some(last) if *t > last => pre,
            _ => interp(&k50_bins, *t).clamp(plateau, pre),
        })
        .collect();

    // ---- KG1000: its zero after the burn, else (data that ends in the
    // burn) the one before the fire.
    let baseline = if kg1000_cut.is_some() {
        zero_before.unwrap_or(0.0)
    } else {
        median(in_window(&good, cfg.kg1000_baseline_window))
            .or_else(|| {
                let last = good.last()?.0;
                median(in_window(&good, (last - 2.0, last)))
            })
            .unwrap_or(0.0)
    };
    let good: Vec<(f64, f64)> = good.into_iter().map(|(t, v)| (t, v - baseline)).collect();
    let smoothed_raw = rolling_median(&good, 5);
    let t_first = smoothed_raw.iter().find(|(t, _)| *t >= 0.0).map(|p| p.0);
    let mut f = vec![0.0; grid.len()];
    let mut fill_until = None;
    if let Some(t_first) = t_first {
        let from = t_first.max(0.0);
        let meas = bins(&smoothed_raw, dt, (from, end_s));
        let start = grid
            .iter()
            .position(|t| *t >= from - 1e-9)
            .unwrap_or(grid.len());
        let y: Vec<f64> = grid[start..].iter().map(|t| interp(&meas, *t)).collect();
        let ys = moving_average(&moving_average(&y, 3), 3);
        for (i, v) in ys.into_iter().enumerate() {
            f[start + i] = v;
        }
        // KG1000 unreadable at the start: bridge with a ramp to its first good level.
        if from > cfg.ignition_delay_s + 0.05 {
            let first = f[start.min(f.len() - 1)];
            for (i, t) in grid.iter().enumerate().take(start) {
                f[i] = if *t <= cfg.ignition_delay_s {
                    0.0
                } else {
                    first * ((t - cfg.ignition_delay_s) / cfg.startup_ramp_s).min(1.0)
                };
            }
            fill_until = Some(from);
        }
        // After its peak, the thrust cell is done once it is back at its baseline.
        let peak_i = (0..f.len())
            .max_by(|a, b| f[*a].total_cmp(&f[*b]))
            .unwrap_or(0);
        if let Some(end) = (peak_i..f.len()).find(|i| f[*i] < 0.5) {
            for v in f.iter_mut().skip(end) {
                *v = 0.0;
            }
        }
        for v in &mut f {
            *v = v.max(0.0);
        }
    }

    // The rocket left KG50 if it held a flat floor while KG1000 took load.
    let contact = good
        .iter()
        .find(|(t, v)| *t >= 0.0 && *v > 5.0)
        .map(|p| p.0);
    let flat = pre - plateau > 3.0 && flat_s >= 0.5;
    let lifted = flat && contact.is_some();
    let lift_off_s = lifted
        .then(|| {
            k50_med
                .iter()
                .find(|(t, v)| *t >= 0.0 && *v <= plateau + 2.0)
                .map(|p| p.0)
        })
        .flatten();

    // ---- combine
    let s = cfg.kg50_scale;
    let total_burned = s * (pre - post);
    let mut frac = vec![0.0; grid.len()];
    let mut thrust = vec![0.0; grid.len()];
    for _ in 0..4 {
        for i in 0..grid.len() {
            // Without the unloading there is no burned mass to correct for.
            let burned = match kg50_last {
                Some(last) if grid[i] > last => 0.0,
                _ => total_burned * frac[i],
            };
            thrust[i] = (G * (f[i] + s * (pre - r[i]) - burned)).max(0.0);
        }
        let mut cum = vec![0.0; grid.len()];
        for i in 1..grid.len() {
            cum[i] = cum[i - 1] + 0.5 * (thrust[i] + thrust[i - 1]) * dt;
        }
        let total = cum[cum.len() - 1];
        if total <= 0.0 {
            return Err(NO_THRUST.into());
        }
        frac = cum.iter().map(|c| c / total).collect();
    }
    let peak = thrust.iter().copied().fold(0.0, f64::max);
    let last = (0..thrust.len())
        .rev()
        .find(|i| thrust[*i] >= 0.01 * peak)
        .unwrap_or(0);
    let mut curve: Vec<(f64, f64)> = vec![(0.0, 0.0)];
    curve.extend(
        grid.iter()
            .zip(&thrust)
            .take(last + 1)
            .filter(|(t, _)| **t > 0.0)
            .map(|(t, v)| (*t, *v)),
    );
    // ---- does the recording hold the whole burn?
    if let Some((t, kg)) = kg1000_cut {
        incomplete.push(format!(
            "the 1000 kg cell's last reading is at T+{t:.2} s with {kg:.0} kg still on it"
        ));
    } else if data_end < cfg.end_s
        && last + 1 == thrust.len()
        && thrust[last] >= BURNING_SHARE * peak
    {
        incomplete.push(format!(
            "the last reading is at T+{:.2} s with {:.0} N of thrust left",
            grid[last], thrust[last]
        ));
    }
    let cut = !incomplete.is_empty();
    if cut && kg50_post_unmeasured {
        incomplete.push(
            "the 50 kg cell's level after the burn is not recorded: all of the fill reading is taken as burned".into(),
        );
    }
    // A cut-off curve stops at the last reading without going to zero.
    let end_t = if cut {
        grid[last]
    } else {
        ((grid[last] + dt) * 1000.0).round() / 1000.0
    };
    if !cut {
        curve.push((end_t, 0.0));
    }

    let total = trapz(&curve);
    let (t_peak, peak) = curve
        .iter()
        .copied()
        .fold((0.0, 0.0), |a, p| if p.1 > a.1 { p } else { a });
    let above: Vec<f64> = curve
        .iter()
        .filter(|p| p.1 >= 0.05 * peak)
        .map(|p| p.0)
        .collect();
    let burn = above.last().copied().unwrap_or(0.0) - above.first().copied().unwrap_or(0.0);
    let f_curve: Vec<(f64, f64)> = grid.iter().zip(&f).map(|(t, v)| (*t, G * v)).collect();
    let kg1000_imp = trapz(&f_curve);
    let fill_imp = fill_until
        .map(|until| {
            trapz(
                &f_curve
                    .iter()
                    .copied()
                    .filter(|p| p.0 <= until)
                    .collect::<Vec<_>>(),
            )
        })
        .unwrap_or(0.0);
    let kg50_term = if kg50_absent { 0.0 } else { total - kg1000_imp };
    let sigma = ((0.10 * (kg1000_imp - fill_imp)).powi(2)
        + (0.6 * fill_imp).powi(2)
        + (0.25 * kg50_term).powi(2))
    .sqrt();

    // ---- quality flags
    let burn_window = (-0.5, end_t);
    let rails_in_burn = k1k_window
        .iter()
        .filter(|(t, v)| {
            *t >= burn_window.0
                && *t <= burn_window.1
                && !(*v > cfg.kg1000_valid.0 && *v < cfg.kg1000_valid.1)
        })
        .count();
    if rails_in_burn > 0 {
        flags.push(Flag::new(
            "kg1000_clamp",
            if rails_in_burn > 20 { "bad" } else { "warn" },
            format!("{rails_in_burn} KG1000 samples at a rail/clamp during the burn (open lead or DAQ supply dip, docs/loadcell-investigation-2026-11.md); {near} more within {RAIL_NEIGHBOURS} readings of them were dropped ({railed} rail samples in the whole window)"),
        ));
    }
    let spikes_in_burn: Vec<(f64, f64)> = spikes
        .iter()
        .copied()
        .filter(|(t, _)| *t >= burn_window.0 && *t <= burn_window.1)
        .collect();
    if let (Some(first), Some(last)) = (spikes_in_burn.first(), spikes_in_burn.last()) {
        flags.push(Flag::new(
            "kg1000_spikes",
            "info",
            format!(
                "{} KG1000 reading(s) during the burn were spikes and were dropped (T{:+.3} to T{:+.3} s): each lay further than {:.0} % of the load from the median of its 7 readings and held for fewer than {PERSIST_SAMPLES}, so the cell cannot have followed it. Changes that hold are kept however fast",
                spikes_in_burn.len(),
                first.0,
                last.0,
                cfg.spike_ratio * 100.0,
            ),
        ));
    }
    if let Some(until) = fill_until {
        let why = if cfg.marked_kg1000.iter().any(|(a, _)| *a < until) {
            "unreadable or marked unreliable"
        } else {
            "unreadable"
        };
        flags.push(Flag::new(
            "kg1000_startup_gap",
            "warn",
            format!("KG1000 {why} until {until:.2} s; bridged with an assumed ramp ({fill_imp:.0} N s, weighted 60 % in the uncertainty)"),
        ));
    }
    let spikes = kg50
        .iter()
        .filter(|(t, v)| *t >= 0.0 && *t <= end_t && (*v < plateau - 5.0 || *v > pre + 5.0))
        .count();
    if spikes > 0 {
        flags.push(Flag::new(
            "kg50_supply_dip_spikes",
            "warn",
            format!("{spikes} KG50 samples outside the physical range during the burn (supply-dip/ground signature); removed by the rolling median"),
        ));
    }
    let gap = max_gap(kg1000, (-0.5, end_t)).max(if kg50_absent {
        0.0
    } else {
        max_gap(kg50, (-0.5, end_t))
    });
    if gap > 0.25 {
        flags.push(Flag::new(
            "missing_samples",
            "warn",
            format!("largest load-cell sample gap in the burn {gap:.2} s"),
        ));
    }
    if let (Some(lift), Some(contact)) = (lift_off_s, contact) {
        if contact > lift + 0.02 {
            flags.push(Flag::new(
                "gap_closing_transient",
                "info",
                format!("KG50 unloaded at {lift:.2} s, KG1000 took load at {contact:.2} s: neither cell carried the rocket in between (net impulse about zero)"),
            ));
        }
    }
    let drop_back_s = if lifted {
        let k1k_end = contact.and_then(|c| {
            grid.iter()
                .zip(&f)
                .find(|(t, v)| **t > c + 0.2 && **v <= 0.0)
                .map(|(t, _)| *t)
        });
        let from = k1k_end.unwrap_or(0.0);
        k50_med
            .iter()
            .find(|(t, v)| *t >= from && *t > lift_off_s.unwrap_or(0.0) + 0.3 && *v > plateau + 2.0)
            .map(|p| p.0)
    } else {
        None
    };
    if let Some(drop) = drop_back_s {
        flags.push(Flag::new(
            "drop_back",
            "info",
            format!(
                "rocket back on KG50 from {drop:.2} s; the tail after that is seen only by KG50"
            ),
        ));
    }
    if !flat && pre - post > 0.0 {
        flags.push(Flag::new("not_lifted", "info", "KG50 never reached a zero-load plateau: thrust stayed below the hanging weight or KG50 was not unloaded"));
    }
    if flat && contact.is_none() {
        flags.push(Flag::new(
            "kg1000_no_load",
            "bad",
            "KG50 held a flat floor but KG1000 never took load: if the rocket lifted, thrust above the hanging weight is unknown (lower bound only)",
        ));
    }
    if !kg50_absent {
        flags.push(Flag::new(
            "kg50_slope",
            "info",
            "the KG50 term scales with the fill-cell slope, which has not been verified with a known mass on the stand",
        ));
    }
    let round1 = |x: f64| (x * 10.0).round() / 10.0;
    Ok(Thrust {
        curve: curve.iter().map(|(t, v)| (*t, round1(*v))).collect(),
        total_impulse_ns: round1(total),
        peak_thrust_n: round1(peak),
        t_peak_s: t_peak,
        burn_time_s: (burn * 100.0).round() / 100.0,
        burn_end_s: end_t,
        average_thrust_n: if burn > 0.0 {
            round1(total / burn)
        } else {
            0.0
        },
        kg1000_impulse_ns: round1(kg1000_imp),
        startup_fill_impulse_ns: round1(fill_imp),
        kg50_term_ns: round1(kg50_term),
        impulse_sigma_ns: round1(sigma),
        kg50_pre_kg: pre,
        kg50_post_kg: post,
        kg50_absent,
        kg50_plateau_kg: plateau,
        lifted,
        lift_off_s,
        drop_back_s,
        flags,
        incomplete,
        kg50_post_unmeasured,
        kg1000_marked,
    })
}
