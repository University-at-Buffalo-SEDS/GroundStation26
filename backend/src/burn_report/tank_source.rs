//! One ox tank pressure source per fire (docs/integration/external-board-sd-format.md,
//! "Tank pressure: one source per fire").
//!
//! The Valve Board's PT (its live telemetry and the copy the DAQ writes to its
//! SD card, `valve_pressure_psi`, datatype `VALVE_PRESSURE_SD_V1`) is used
//! when it is present and healthy; otherwise an external board's tank PT (the
//! HTFP's `tank_pressure_v`). The two are never summed or averaged: the other
//! one stays visible as the secondary trace.
//!
//! Healthy means: no Valve Board sensor fault report (F invalid, S stale,
//! I implausible) in the fire window, and readings that are not railed
//! (≥ 1990 psi: the 2000 psi end of scale a floating input reads), not
//! floating (median under 20 psi: a disconnected input reads about 0 with
//! spikes) and not flat (a dead sensor does not move through the burn).
use serde::{Deserialize, Serialize};

/// `valve_board` | `htfp` | `none`.
pub const VALVE_BOARD: &str = "valve_board";
pub const HTFP: &str = "htfp";
pub const NONE: &str = "none";

/// Readings at or above this are at the 2000 psi rail.
pub const RAIL_PSI: f64 = 1990.0;
/// Half or more of the readings at the rail: railed.
pub const RAIL_FRACTION: f64 = 0.5;
/// A median under this through the burn: floating or not connected.
pub const FLOATING_MEDIAN_PSI: f64 = 20.0;
/// A 5–95 % spread under this through a burn longer than [`FLAT_MIN_BURN_S`]: flat.
pub const FLAT_SPREAD_PSI: f64 = 2.0;
pub const FLAT_MIN_BURN_S: f64 = 0.5;
/// Fewer readings than this in the window: absent.
pub const MIN_SAMPLES: usize = 5;
/// The window judged, from the ignition reference: 1.5 s before to 1 s after the burn.
pub const BEFORE_S: f64 = 1.5;
pub const AFTER_S: f64 = 1.0;

/// The health of one tank PT source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    /// No (or too few) readings around the burn.
    Absent,
    /// The board turned its tank PT off (`tank_pressure_disabled`).
    DisabledAtSource,
    /// The Valve Board reported a sensor fault (F/S/I) in the fire window.
    SensorFault,
    Railed,
    Floating,
    Flat,
}

impl Health {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Absent => "no readings around the burn",
            Self::DisabledAtSource => "turned off at the source (tank_pressure_disabled)",
            Self::SensorFault => "Valve Board sensor fault report (F/S/I) in the fire window",
            Self::Railed => "railed at the 2000 psi end of scale",
            Self::Floating => "floating: reads about 0 psi through the burn",
            Self::Flat => "flat: does not move through the burn",
        }
    }
}

/// Which tank PT the report uses, why, and how each source looked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TankSource {
    /// `valve_board`, `htfp` or `none`.
    pub used: String,
    pub reason: String,
    pub valve_board: Health,
    pub htfp: Health,
    /// The other source, kept as the secondary trace (`tank_secondary_curve`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<String>,
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

/// The health of a PT from its (t s from ignition, psi) readings.
pub fn assess(readings: &[(f64, f64)], burn_end_s: f64) -> Health {
    let end = burn_end_s.max(FLAT_MIN_BURN_S) + AFTER_S;
    let mut v: Vec<f64> = readings
        .iter()
        .filter(|(t, p)| *t >= -BEFORE_S && *t <= end && p.is_finite())
        .map(|(_, p)| *p)
        .collect();
    if v.len() < MIN_SAMPLES {
        return Health::Absent;
    }
    v.sort_by(f64::total_cmp);
    let railed = v.iter().filter(|p| **p >= RAIL_PSI).count();
    if railed as f64 >= v.len() as f64 * RAIL_FRACTION {
        return Health::Railed;
    }
    if quantile(&v, 0.5) < FLOATING_MEDIAN_PSI {
        return Health::Floating;
    }
    if burn_end_s > FLAT_MIN_BURN_S && quantile(&v, 0.95) - quantile(&v, 0.05) < FLAT_SPREAD_PSI {
        return Health::Flat;
    }
    Health::Healthy
}

/// Chooses the fire's one tank PT source.
///
/// `vb_faults`: Valve Board F/S/I reports in the fire window;
/// `htfp_disabled`: the external board's file or stream says
/// `tank_pressure_disabled`.
pub fn select(
    vb: &[(f64, f64)],
    htfp: &[(f64, f64)],
    vb_faults: usize,
    htfp_disabled: bool,
    burn_end_s: f64,
) -> TankSource {
    let mut valve_board = assess(vb, burn_end_s);
    if vb_faults > 0 && valve_board != Health::Absent {
        valve_board = Health::SensorFault;
    }
    let htfp_health = if htfp_disabled && htfp.is_empty() {
        Health::DisabledAtSource
    } else {
        assess(htfp, burn_end_s)
    };
    let htfp_usable = !matches!(htfp_health, Health::Absent | Health::DisabledAtSource);
    let (used, reason) = if valve_board == Health::Healthy {
        (
            VALVE_BOARD,
            "Valve Board PT present and healthy".to_string(),
        )
    } else if htfp_usable {
        (
            HTFP,
            format!(
                "Valve Board PT {}; using the HTFP tank PT{}",
                valve_board.describe(),
                if htfp_health == Health::Healthy {
                    String::new()
                } else {
                    format!(" (itself {})", htfp_health.describe())
                }
            ),
        )
    } else if valve_board != Health::Absent {
        (
            VALVE_BOARD,
            format!(
                "Valve Board PT {} and no HTFP tank PT ({}): its readings are suspect",
                valve_board.describe(),
                htfp_health.describe()
            ),
        )
    } else {
        (
            NONE,
            format!(
                "no tank PT: Valve Board {}, HTFP {}",
                valve_board.describe(),
                htfp_health.describe()
            ),
        )
    };
    let secondary = match used {
        VALVE_BOARD if htfp_usable => Some(HTFP.to_string()),
        HTFP if valve_board != Health::Absent => Some(VALVE_BOARD.to_string()),
        _ => None,
    };
    TankSource {
        used: used.into(),
        reason,
        valve_board,
        htfp: htfp_health,
        secondary,
    }
}
