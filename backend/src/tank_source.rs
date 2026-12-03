//! The one ox tank pressure source rule (docs/integration/htfp-live-ingest.md
//! section 3, docs/integration/external-board-sd-format.md section 6).
//!
//! A fire uses exactly one tank PT: the Valve Board's (its live telemetry, and
//! the copy the DAQ writes to its SD card as `valve_pressure_psi`) when it is
//! present and healthy, else the HTFP's. The two are never summed or averaged;
//! the other one stays recorded and shown as the secondary trace.
//!
//! The health test is one [`Tracker`] fed the readings in time order, with
//! the thresholds below, and one decision table, [`choose`]. Two thin
//! adapters apply it:
//!
//! * live, per fire as it happens: `htfp_live/tank_source.rs` (streaming,
//!   latched per fire, T0 = the launch clock's);
//! * after the fire, on the merged files: [`select`], called by the burn
//!   report (whole window, T0 = the ignition reference).
//!
//! Display and record only: nothing here feeds overpressure protection,
//! Abort, fill or any other automatic decision.
//!
//! std and serde only: the UI's offline review keeps an exact copy
//! (`scripts/check_review_port.py` in the UI repository).
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// `source` values: `valve_board` | `htfp` | `none`.
pub const VALVE_BOARD: &str = "valve_board";
pub const HTFP: &str = "htfp";
pub const NONE: &str = "none";

/// The fire window, the DAQ launch file's: T0 - 15 s to T0 + 20 s.
pub const FIRE_PRE_MS: i64 = 15_000;
pub const FIRE_POST_MS: i64 = 20_000;
/// Valve Board F/S/I fault reports count from this long before the fire
/// window to its end (outside a fire: the last 60 s).
pub const FAULT_LOOKBACK_MS: i64 = 60_000;
/// No reading for longer than this: absent.
pub const ABSENT_MS: i64 = 1_000;
/// The Valve Board PT reads 0-2000 psi: a reading at or beyond these, or an
/// invalid (over range) one, is at a rail.
pub const RAIL_LOW_PSI: f64 = -25.0;
pub const RAIL_HIGH_PSI: f64 = 1_990.0;
/// Railed and floating are judged over the readings of the last second, once
/// the readings cover a whole second and there are at least
/// [`SPAN_MIN_SAMPLES`] of them: half or more at a rail is railed; half or
/// more under [`FLOATING_PSI`] before T0 is floating.
pub const SPAN_MS: i64 = 1_000;
pub const SPAN_MIN_SAMPLES: usize = 5;
/// The Valve Board tank PT has up to 20 psi of noise, connected or floating
/// (hardware, 2026-12): a floating input reads about 0 ± 20 psi, and so does
/// a connected PT on a vented tank. Floating is therefore judged only where
/// the tank must be pressurized (in the fire window before T0, the tank full
/// at several hundred psi), never at rest, with a margin over the noise:
/// half or more of a second's readings under this is floating.
pub const NOISE_PSI: f64 = 20.0;
pub const FLOATING_PSI: f64 = 2.0 * NOISE_PSI;
/// Bit-identical readings of at least [`FLOATING_PSI`] for this long (and at
/// least this many) lasting past T0 are flat: the tank drains once the burn
/// starts, and a connected PT's noise (up to [`NOISE_PSI`]) never repeats a
/// value for 3 s, so a stuck sensor is the only one that reads flat. At rest a
/// PT may repeat itself, and a drained tank reads about 0; neither is flat.
pub const FLAT_MS: i64 = 3_000;
pub const FLAT_MIN_SAMPLES: u32 = 10;
/// The burn report judges readings from this long before ignition ...
pub const BEFORE_IGNITION_MS: i64 = 1_500;
/// ... to this long after the burn, and at least [`FLAT_MS`] in all.
pub const AFTER_BURN_MS: i64 = 1_000;

/// The health of one tank PT source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    /// No reading for more than 1 s.
    Absent,
    /// The board turned its tank PT off (`tank_pressure_disabled`).
    DisabledAtSource,
    /// The Valve Board reported a tank PT fault (F invalid, S stale,
    /// I implausible).
    SensorFault,
    Railed,
    Floating,
    Flat,
}

impl Health {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Absent => "absent (no reading for 1 s)",
            Self::DisabledAtSource => "turned off at the source (tank_pressure_disabled)",
            Self::SensorFault => {
                "reported faulty by the Valve Board (F invalid, S stale or I implausible)"
            }
            Self::Railed => "railed (at the -25/1990 psi end of scale or over range)",
            Self::Floating => "floating (under 40 psi before T0, the tank full)",
            Self::Flat => "flat (bit-identical for 3 s past T0)",
        }
    }

    /// A source the fire can be recorded from (its readings may still be
    /// suspect).
    pub fn usable(self) -> bool {
        !matches!(self, Self::Absent | Self::DisabledAtSource)
    }

    /// The one order of precedence: absent, sensor fault, then the readings'
    /// own problem (railed, floating, flat).
    pub fn classify(absent: bool, sensor_fault: bool, readings: Option<Health>) -> Health {
        if absent {
            Self::Absent
        } else if sensor_fault {
            Self::SensorFault
        } else {
            readings.unwrap_or(Self::Healthy)
        }
    }
}

/// Which tank PT a fire uses, why, and how each source looked. The live
/// `tank_pressure_source` and the burn report's `tank_pressure_source` (and
/// the capture's `details.tank_pressure_source`) carry these fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TankSource {
    /// `valve_board`, `htfp` or `none`.
    pub source: String,
    pub reason: String,
    pub valve_board: Health,
    pub htfp: Health,
    /// The other source, kept as the secondary trace.
    #[serde(default)]
    pub secondary: Option<String>,
    /// The Valve Board PT is used although it is not healthy (no usable HTFP
    /// PT): its readings are suspect.
    #[serde(default)]
    pub tank_pt_suspect: bool,
}

/// The decision table, the same live and after the fire:
///
/// 1. the Valve Board PT when it is healthy;
/// 2. else the HTFP PT when it is usable (present, not disabled at the source);
/// 3. else the Valve Board PT anyway when it has readings, `tank_pt_suspect`;
/// 4. else none.
pub fn choose(valve_board: Health, htfp: Health) -> TankSource {
    let (source, reason, suspect) = if valve_board == Health::Healthy {
        (
            VALVE_BOARD,
            "Valve Board PT present and healthy".to_string(),
            false,
        )
    } else if htfp.usable() {
        let itself = if htfp == Health::Healthy {
            String::new()
        } else {
            format!(" (itself {})", htfp.describe())
        };
        (
            HTFP,
            format!(
                "Valve Board PT {}; using the HTFP tank PT{itself}",
                valve_board.describe()
            ),
            false,
        )
    } else if valve_board != Health::Absent {
        (
            VALVE_BOARD,
            format!(
                "Valve Board PT {}, the HTFP tank PT {}: the Valve Board PT is used, its readings are suspect",
                valve_board.describe(),
                htfp.describe()
            ),
            true,
        )
    } else {
        (
            NONE,
            format!(
                "no tank PT: Valve Board {}, HTFP {}",
                valve_board.describe(),
                htfp.describe()
            ),
            false,
        )
    };
    let secondary = match source {
        VALVE_BOARD if htfp.usable() => Some(HTFP.to_string()),
        HTFP if valve_board != Health::Absent => Some(VALVE_BOARD.to_string()),
        _ => None,
    };
    TankSource {
        source: source.into(),
        reason,
        valve_board,
        htfp,
        secondary,
        tank_pt_suspect: suspect,
    }
}

/// Whether a Valve Board fault report at `fault_ms` counts for the fire whose
/// T0 is `t0_ms`.
pub fn fault_counts(fault_ms: i64, t0_ms: i64) -> bool {
    fault_ms >= t0_ms - FIRE_PRE_MS - FAULT_LOOKBACK_MS && fault_ms <= t0_ms + FIRE_POST_MS
}

/// Where a reading falls relative to the fire, which decides what it can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// No fire, or outside its window: railed only.
    Rest,
    /// In the fire window before T0, the tank full: railed or floating.
    Pressurized,
    /// From T0: railed, or the end of a flat run.
    Burn,
}

impl Phase {
    /// The phase of a reading at `t_ms` for a fire at `t0_ms`.
    pub fn of(t_ms: i64, t0_ms: Option<i64>) -> Self {
        match t0_ms {
            Some(t0) if t_ms >= t0 - FIRE_PRE_MS && t_ms < t0 => Self::Pressurized,
            Some(t0) if t_ms >= t0 && t_ms <= t0 + FIRE_POST_MS => Self::Burn,
            _ => Self::Rest,
        }
    }
}

/// The streaming health test of one PT. Feed every reading in time order;
/// it notes when each problem was last seen.
#[derive(Clone, Debug, Default)]
pub struct Tracker {
    last_ms: Option<i64>,
    /// Start of the readings since the last gap over [`ABSENT_MS`].
    since_gap_ms: Option<i64>,
    /// A gap over [`ABSENT_MS`] ended at this reading.
    gap_at: Option<i64>,
    /// The last second: (t, at a rail, under the floating level before T0).
    recent: VecDeque<(i64, bool, bool)>,
    recent_railed: usize,
    recent_low: usize,
    /// (since, value bits, readings) of the current bit-identical run.
    run: Option<(i64, u64, u32)>,
    railed_at: Option<i64>,
    floating_at: Option<i64>,
    flat_at: Option<i64>,
}

impl Tracker {
    /// One reading (None: invalid or over range, counted at a rail).
    pub fn observe(&mut self, t_ms: i64, psi: Option<f64>, phase: Phase) {
        if self.last_ms.is_none_or(|last| t_ms - last > ABSENT_MS) {
            if self.last_ms.is_some() {
                self.gap_at = Some(t_ms);
            }
            self.since_gap_ms = Some(t_ms);
            self.recent.clear();
            self.recent_railed = 0;
            self.recent_low = 0;
        }
        self.last_ms = Some(t_ms);
        let psi = psi.filter(|p| p.is_finite());
        let railed = psi.is_none_or(|p| p <= RAIL_LOW_PSI || p >= RAIL_HIGH_PSI);
        let low = phase == Phase::Pressurized && psi.is_some_and(|p| p < FLOATING_PSI);
        self.recent.push_back((t_ms, railed, low));
        self.recent_railed += usize::from(railed);
        self.recent_low += usize::from(low);
        while let Some(&(t, r, l)) = self.recent.front() {
            if t > t_ms - SPAN_MS {
                break;
            }
            self.recent.pop_front();
            self.recent_railed -= usize::from(r);
            self.recent_low -= usize::from(l);
        }
        let judged = self.recent.len() >= SPAN_MIN_SAMPLES
            && self.since_gap_ms.is_some_and(|s| t_ms - s >= SPAN_MS);
        if judged && self.recent_railed * 2 >= self.recent.len() {
            self.railed_at = Some(t_ms);
        }
        if judged && self.recent_low * 2 >= self.recent.len() {
            self.floating_at = Some(t_ms);
        }
        match (psi.filter(|p| *p >= FLOATING_PSI), &mut self.run) {
            (Some(p), Some((since, bits, count))) if *bits == p.to_bits() => {
                *count += 1;
                if phase == Phase::Burn && t_ms - *since >= FLAT_MS && *count >= FLAT_MIN_SAMPLES {
                    self.flat_at = Some(t_ms);
                }
            }
            (Some(p), _) => self.run = Some((t_ms, p.to_bits(), 1)),
            (None, _) => self.run = None,
        }
    }

    /// A reading at most [`ABSENT_MS`] before `now_ms`.
    pub fn present(&self, now_ms: i64) -> bool {
        self.last_ms.is_some_and(|t| now_ms - t <= ABSENT_MS)
    }

    /// A gap over [`ABSENT_MS`] ended at or after `since_ms`.
    pub fn gap_since(&self, since_ms: i64) -> bool {
        self.gap_at.is_some_and(|t| t >= since_ms)
    }

    /// The readings' problem seen at or after `since_ms`, by precedence:
    /// railed, floating, flat.
    pub fn problem_since(&self, since_ms: i64) -> Option<Health> {
        [
            (self.railed_at, Health::Railed),
            (self.floating_at, Health::Floating),
            (self.flat_at, Health::Flat),
        ]
        .into_iter()
        .find(|(at, _)| at.is_some_and(|t| t >= since_ms))
        .map(|(_, health)| health)
    }
}

/// The whole-window adapter: the health of a PT from its (s from the
/// ignition reference, psi) readings, judged from 1.5 s before ignition to
/// 1 s after the burn (at least 3 s), T0 = the ignition reference.
pub fn assess(readings: &[(f64, f64)], burn_end_s: f64) -> Health {
    let from = -BEFORE_IGNITION_MS;
    let to = ((burn_end_s * 1000.0).round() as i64 + AFTER_BURN_MS).max(from + FLAT_MS);
    let mut v: Vec<(i64, f64)> = readings
        .iter()
        .map(|(t, p)| ((t * 1000.0).round() as i64, *p))
        .filter(|(t, _)| *t >= from && *t <= to)
        .collect();
    v.sort_by_key(|(t, _)| *t);
    let mut tracker = Tracker::default();
    for (t, p) in &v {
        tracker.observe(*t, Some(*p), Phase::of(*t, Some(0)));
    }
    let absent = match (v.first(), v.last()) {
        (Some((first, _)), Some((last, _))) => {
            first - from > ABSENT_MS || to - last > ABSENT_MS || tracker.gap_since(from)
        }
        _ => true,
    };
    Health::classify(absent, false, tracker.problem_since(from))
}

/// The whole-window adapter's choice of the fire's one tank PT source.
///
/// `vb_faults`: Valve Board F/S/I reports that count for the fire
/// ([`fault_counts`]); `htfp_disabled`: the external board's file says
/// `tank_pressure_disabled`.
pub fn select(
    vb: &[(f64, f64)],
    htfp: &[(f64, f64)],
    vb_faults: usize,
    htfp_disabled: bool,
    burn_end_s: f64,
) -> TankSource {
    let readings = assess(vb, burn_end_s);
    let valve_board = Health::classify(
        readings == Health::Absent,
        vb_faults > 0,
        Some(readings).filter(|h| *h != Health::Healthy),
    );
    let htfp_health = if htfp_disabled && htfp.is_empty() {
        Health::DisabledAtSource
    } else {
        assess(htfp, burn_end_s)
    };
    choose(valve_board, htfp_health)
}
