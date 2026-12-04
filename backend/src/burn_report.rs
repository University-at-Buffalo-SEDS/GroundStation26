//! Burn report: the motor's thrust, impulse and quality, computed by the
//! station right after every burn (docs/apogee-planner.md section 8).
//!
//! - **Provisional, live:** 40 s after a launch/HITL capture starts (or when
//!   it ends, if sooner) the report is computed from the station's recent
//!   telemetry cache and announced.
//! - **Provisional, saved:** when the capture is materialized the report is
//!   recomputed from its `recording.db` and saved beside it
//!   (`burn_report.json`, `burn_thrust.csv`).
//! - **Final:** when the DAQ's SD launch file is attached to the capture
//!   (`recording_store::board_sd::offer_file`) the report is recomputed from
//!   the merged DAQ SD + telemetry series (DAQ preferred for the load cells
//!   and the chamber PT) and marked final. An external board's launch file
//!   (the HTFP's, docs/integration/external-board-sd-format.md) is merged
//!   the same way (after the DAQ's, before the telemetry) and also makes it
//!   final.
//! - **HTFP live stream:** the `HTFP_LIVE` rows the HTFP streams during the
//!   fire (docs/integration/htfp-live-ingest.md) are the lowest-priority
//!   load-cell source (after the DAQ SD file, the HTFP SD file and the DAQ's
//!   telemetry) and the HTFP PT trace, so a fire with no DAQ has a
//!   provisional report from live data alone; the HTFP's SD launch file
//!   replaces them once merged. `trace_sources` names where each trace came
//!   from.
//! - **No KG50:** an HTFP without a calibrated 50 kg cell (`kg50_absent`)
//!   gives a report from KG1000 alone (`kg50_absent`; the fill reading and
//!   the masses derived from it are left out, never estimated).
//! - **Tank pressure:** one source per fire, the Valve Board PT when present
//!   and healthy, else the HTFP's (`tank_pressure_source`, the rule in `tank_source.rs`);
//!   never summed or averaged.
//! - **Chamber pressure:** one source per fire, the DAQ chamber PT when
//!   present and healthy, else the HTFP's in its `chamber` pressure role
//!   (`chamber_pressure_source`, the rule in `chamber_source.rs`); never
//!   summed or averaged.
//!
//! Each saved report feeds the fire archive as a pending record; HITL or
//! simulator reports are marked simulated and kept out of the motor fit.
use crate::auth::Permission;
use crate::chamber_source;
use crate::recording_store::{CAPTURE_FILE, EventKind, MANIFEST_FILE, Manifest};
use crate::state::AppState;
use crate::tank_source;
use axum::{
    Json,
    extract::{Path as AxPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

#[cfg(test)]
mod htfp_only_tests;
pub(crate) mod merge;
pub(crate) mod phases;
#[cfg(test)]
pub(crate) mod phases_tests;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod thrust;

use merge::{Channel, Sample, Source};
use thrust::Flag;

pub(crate) const REPORT_FILE: &str = "burn_report.json";
pub(crate) const CURVE_FILE: &str = "burn_thrust.csv";
/// The live provisional report waits this long after the capture starts.
const LIVE_AFTER_START_MS: i64 = 40_000;
/// Telemetry before the ignition reference used for the pre-burn level.
const PRE_MS: i64 = 10_000;
/// Telemetry after it (the post-burn KG50 level needs ~12-20 s).
const POST_MS: i64 = 30_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Provisional,
    Final,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Chamber {
    pub valid: bool,
    pub peak_psi: f64,
    pub mean_psi: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub daq_sd: bool,
    pub gs_telemetry: bool,
    pub daq_rows: usize,
    pub gs_rows: usize,
    /// An external board's (HTFP) SD launch file is merged.
    #[serde(default)]
    pub htfp_sd: bool,
    #[serde(default)]
    pub htfp_rows: usize,
    /// The HTFP live stream (`HTFP_LIVE`) supplied samples: only while no
    /// HTFP SD launch file is merged.
    #[serde(default)]
    pub htfp_live: bool,
    #[serde(default)]
    pub htfp_live_rows: usize,
}

/// Where each trace of a report came from, in this order:
/// `daq_sd`, `htfp_sd`, `daq_telemetry` / `valve_board_telemetry` (the
/// station's radio telemetry of that board), `htfp_live` (the HTFP's live
/// stream). Empty: no samples in the report window. `tank` and `chamber`
/// are the chosen PT's (`tank_pressure_source`, `chamber_pressure_source`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TraceSources {
    pub kg1000: Vec<String>,
    pub kg50: Vec<String>,
    pub tank: Vec<String>,
    pub chamber: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BurnReport {
    pub id: String,
    pub capture_id: Option<String>,
    pub capture_label: String,
    pub status: Status,
    pub simulated: bool,
    pub mode: String,
    pub created_ms: i64,
    /// Network time of the ignition reference (main valve open, or detected).
    pub ignition_ms: i64,
    pub ignition_source: String,
    pub total_impulse_ns: f64,
    pub burn_time_s: f64,
    pub peak_thrust_n: f64,
    pub average_thrust_n: f64,
    pub impulse_sigma_ns: f64,
    pub flags: Vec<String>,
    /// (t s from the ignition reference, thrust N).
    pub curve: Vec<[f64; 2]>,
    pub propellant_consumed_kg: Option<f64>,
    pub isp_s: Option<f64>,
    /// The KG50 reading just before ignition (the station's fill reading);
    /// absent with `kg50_absent`.
    pub fill_at_ignition_kg: Option<f64>,
    pub fill_after_kg: Option<f64>,
    pub tank_psi_at_ignition: Option<f64>,
    /// Tank PT just after the burn (median over burn end .. +1 s).
    #[serde(default)]
    pub tank_psi_end: Option<f64>,
    /// End of the burn (5 % of peak) from the ignition reference, s.
    #[serde(default)]
    pub burn_end_s: f64,
    /// N2O loaded (the KG50 fill reading at ignition, taken as all
    /// expelled), the fuel burnt (propellant consumed minus that) and their
    /// ratio. Estimates: absent when the masses do not support them.
    #[serde(default)]
    pub oxidizer_kg: Option<f64>,
    #[serde(default)]
    pub fuel_kg: Option<f64>,
    #[serde(default)]
    pub of_ratio: Option<f64>,
    pub chamber: Option<Chamber>,
    pub coverage: Coverage,
    pub quality_flags: Vec<Flag>,
    pub kg1000_impulse_ns: f64,
    pub kg50_term_ns: f64,
    pub startup_fill_impulse_ns: f64,
    pub archive_id: Option<String>,
    /// Ox tank pressure (psig) from the ignition reference, 0.1 s bin medians: the motor fit uses it.
    #[serde(default)]
    pub tank_curve: Vec<[f64; 2]>,
    /// Chamber pressure (psig) from the ignition reference, 0.1 s bin medians, when the PT read.
    #[serde(default)]
    pub chamber_curve: Vec<[f64; 2]>,
    /// The hybrid motor model's prediction for this fill and tank pressure, for the overlay.
    #[serde(default)]
    pub predicted: Option<Predicted>,
    /// A thrust load cell was over range (beyond the ADC's full scale) for
    /// longer than can be bridged inside the burn: the impulse is a lower
    /// bound (above +full scale) or unknown there.
    #[serde(default)]
    pub impulse_lower_bound: bool,
    /// Total over-range time of the thrust load cells inside the analysed
    /// window that was not bridged, s.
    #[serde(default)]
    pub over_range_gap_s: f64,
    /// Highest ox tank pressure from 1.5 s before the ignition reference to
    /// the end of the burn (0.1 s medians), psig.
    #[serde(default)]
    pub tank_psi_max: Option<f64>,
    /// The burn's phases: ignition, liquid burn, liquid→vapour transition,
    /// vapour tail, burnout (`phases.rs`, docs/apogee-planner.md section 8.1).
    #[serde(default)]
    pub phases: Option<phases::BurnPhases>,
    /// The conditions at the fire.
    #[serde(default)]
    pub environment: Environment,
    /// Which tank PT `tank_curve` and the tank values come from, and why
    /// (`crate::tank_source`, the same rule as live).
    #[serde(default)]
    pub tank_pressure_source: Option<tank_source::TankSource>,
    /// The other tank PT (`tank_pressure_source.secondary`), 0.1 s bin medians: shown,
    /// never combined with the chosen one.
    #[serde(default)]
    pub tank_secondary_curve: Vec<[f64; 2]>,
    /// Which chamber PT `chamber`, `chamber_curve` and the chamber flags come
    /// from, and why (`crate::chamber_source`, the same rule as live).
    #[serde(default)]
    pub chamber_pressure_source: Option<chamber_source::ChamberSource>,
    /// The other chamber PT (`chamber_pressure_source.secondary`), 0.1 s bin
    /// medians: shown, never combined with the chosen one.
    #[serde(default)]
    pub chamber_secondary_curve: Vec<[f64; 2]>,
    /// No KG50 data (an HTFP without a calibrated 50 kg cell): the thrust is
    /// g·KG1000 alone, and the fill reading, propellant consumed, Isp, O/F and
    /// the model prediction are absent (flag `kg50_absent` says why).
    #[serde(default)]
    pub kg50_absent: bool,
    /// Which data source each trace came from.
    #[serde(default)]
    pub trace_sources: TraceSources,
}

/// The conditions at the fire: the fill and N2O state from the burn's own
/// data; the ambient from the weather the station planned with, when it did.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Environment {
    pub fill_kg: Option<f64>,
    pub tank_psi_at_ignition: Option<f64>,
    /// N2O temperature at ignition, °C, and where it comes from (`measured`,
    /// or `saturation` of the ignition tank pressure: self-pressurised N2O).
    pub n2o_temp_c: Option<f64>,
    pub n2o_temp_source: Option<String>,
    pub ambient_c: Option<f64>,
    pub ambient_pa: Option<f64>,
    /// Where the ambient comes from (`applied plan weather`).
    pub ambient_source: Option<String>,
}

impl Environment {
    /// The fill and N2O state from a report's own values.
    pub(crate) fn from_burn(fill_kg: Option<f64>, tank_psig: Option<f64>) -> Self {
        let n2o = tank_psig.filter(|p| *p > 20.0).map(|p| {
            use crate::apogee_planner::hybrid;
            ((hybrid::tsat((p + 14.696) * hybrid::PSI) - 273.15) * 10.0).round() / 10.0
        });
        Self {
            fill_kg,
            tank_psi_at_ignition: tank_psig,
            n2o_temp_c: n2o,
            n2o_temp_source: n2o.map(|_| "saturation".into()),
            ..Default::default()
        }
    }
    /// The ambient from an applied plan (`details.apogee_plan` of a capture).
    pub(crate) fn with_plan(mut self, plan: Option<&serde_json::Value>) -> Self {
        let Some(plan) = plan else { return self };
        let weather = plan
            .pointer("/plan/weather")
            .or_else(|| plan.pointer("/weather"));
        if let Some(w) = weather {
            self.ambient_c = w["surface_temp_c"].as_f64();
            self.ambient_pa = w["surface_pressure_pa"]
                .as_f64()
                .filter(|p| (50_000.0..=110_000.0).contains(p));
            if self.ambient_c.is_some() || self.ambient_pa.is_some() {
                self.ambient_source = Some("applied plan weather".into());
            }
        }
        self
    }
}

/// The phases of a burn from its report curves: the thrust only when the
/// load cells measured it (`kg1000_no_load` leaves a lower bound only).
pub(crate) fn detect_phases(
    curve: &[[f64; 2]],
    tank: &[[f64; 2]],
    chamber: &[[f64; 2]],
    thrust_trusted: bool,
) -> phases::BurnPhases {
    phases::detect(
        &phases::Channels {
            thrust: if thrust_trusted { curve } else { &[] },
            tank,
            chamber,
            valve_open_s: Some(0.0),
        },
        &phases::Params::default(),
    )
}

/// An over-range stretch this short is bridged by the curve (its samples are
/// left out and the neighbours carry the curve): at most this many samples
/// and this long. 2 samples / 5 ms at the DAQ's 1 kHz raw rate is a quarter
/// of the 20 ms publish bin and far below the motor's ~100 ms thrust rise,
/// so leaving it out changes the impulse by well under 0.1 %; anything
/// longer can hide the thrust peak and is reported as a gap instead.
pub(crate) const OVER_RANGE_BRIDGE_MAX_SAMPLES: usize = 2;
pub(crate) const OVER_RANGE_BRIDGE_MAX_MS: i64 = 5;

/// One over-range stretch of a channel: consecutive over-range samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OverRangeGap {
    pub start_ms: i64,
    pub end_ms: i64,
    pub samples: usize,
    pub low: bool,
}

impl OverRangeGap {
    pub(crate) fn bridged(&self) -> bool {
        self.samples <= OVER_RANGE_BRIDGE_MAX_SAMPLES
            && self.end_ms - self.start_ms <= OVER_RANGE_BRIDGE_MAX_MS
    }
}

/// Over-range stretches of a time-sorted series whose over-range samples are
/// ±Inf markers.
pub(crate) fn over_range_gaps(series: &[Sample]) -> Vec<OverRangeGap> {
    let mut gaps: Vec<OverRangeGap> = Vec::new();
    let mut open = false;
    for s in series {
        if s.value.is_infinite() {
            match gaps.last_mut() {
                Some(gap) if open => {
                    gap.end_ms = s.t_ms;
                    gap.samples += 1;
                    gap.low |= s.value < 0.0;
                }
                _ => gaps.push(OverRangeGap {
                    start_ms: s.t_ms,
                    end_ms: s.t_ms,
                    samples: 1,
                    low: s.value < 0.0,
                }),
            }
            open = true;
        } else {
            open = false;
        }
    }
    gaps
}

/// The hybrid motor model's prediction of a burn (docs/hybrid-motor-model.md section 7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Predicted {
    pub model: String,
    pub grain: String,
    pub fill_kg: f64,
    pub tank_c: f64,
    pub impulse_ns: f64,
    pub burn_time_s: f64,
    pub peak_thrust_n: f64,
    /// (t s, thrust N), (t s, tank psig), (t s, chamber psig) every 0.05 s.
    pub curve: Vec<[f64; 2]>,
    pub tank_curve: Vec<[f64; 2]>,
    pub chamber_curve: Vec<[f64; 2]>,
}

/// The calibrated model's burn for a fill reading and an ignition tank pressure (saturated N2O).
pub(crate) fn predict(fill_kg: f64, tank_psig: f64, ambient_pa: f64) -> Option<Predicted> {
    use crate::apogee_planner::hybrid;
    if !(tank_psig > 20.0) {
        return None;
    }
    let tank_c = hybrid::tsat((tank_psig + 14.696) * hybrid::PSI) - 273.15;
    predict_for(fill_kg, tank_c, 0.0, None, ambient_pa)
}

/// The calibrated model's burn for archived conditions: fill reading, tank temperature, supercharge and grain
/// (None = the spec's fire grain).
pub(crate) fn predict_for(
    fill_kg: f64,
    tank_c: f64,
    supercharge_psig: f64,
    grain: Option<&str>,
    ambient_pa: f64,
) -> Option<Predicted> {
    use crate::apogee_planner::hybrid;
    if !(fill_kg > 0.1 && tank_c.is_finite()) {
        return None;
    }
    let grain = grain
        .filter(|g| hybrid::spec()["grains"].get(*g).is_some())
        .unwrap_or(hybrid::fire_grain());
    let p = hybrid::Params::from_spec(hybrid::spec(), Some(grain), true).ok()?;
    let b = hybrid::simulate(
        &p,
        hybrid::data(),
        fill_kg,
        tank_c,
        supercharge_psig,
        ambient_pa,
        0.01,
    );
    let pick = |f: &dyn Fn(&hybrid::Sample) -> f64| -> Vec<[f64; 2]> {
        b.samples
            .iter()
            .step_by(5)
            .map(|s| {
                [
                    (s.t * 1000.0).round() / 1000.0,
                    (f(s) * 10.0).round() / 10.0,
                ]
            })
            .collect()
    };
    Some(Predicted {
        model: "hybrid_motor (calibrated)".into(),
        grain: grain.into(),
        fill_kg,
        tank_c,
        impulse_ns: b.summary.impulse_ns,
        burn_time_s: b.summary.burn_time_s,
        peak_thrust_n: b.summary.peak_thrust_n,
        curve: pick(&|s| s.thrust),
        tank_curve: pick(&|s| s.p_tank / hybrid::PSI - 14.696),
        chamber_curve: pick(&|s| (s.pc - ambient_pa) / hybrid::PSI),
    })
}

/// 0.1 s bin medians of (t, value) from 0 to `end` s.
fn binned(points: &[(f64, f64)], end: f64) -> Vec<[f64; 2]> {
    let mut bins: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for (t, v) in points {
        if *t >= 0.0 && *t < end {
            bins.entry((*t / 0.1) as i64).or_default().push(*v);
        }
    }
    bins.into_iter()
        .filter_map(|(i, v)| {
            Some([
                ((i as f64 + 0.5) * 0.1 * 100.0).round() / 100.0,
                (median(v)? * 10.0).round() / 10.0,
            ])
        })
        .collect()
}

#[derive(Serialize)]
struct Summary<'a> {
    id: &'a str,
    capture_id: &'a Option<String>,
    capture_label: &'a str,
    status: Status,
    simulated: bool,
    mode: &'a str,
    created_ms: i64,
    total_impulse_ns: f64,
    burn_time_s: f64,
    peak_thrust_n: f64,
    flags: &'a [String],
}

impl BurnReport {
    fn summary(&self) -> Summary<'_> {
        Summary {
            id: &self.id,
            capture_id: &self.capture_id,
            capture_label: &self.capture_label,
            status: self.status,
            simulated: self.simulated,
            mode: &self.mode,
            created_ms: self.created_ms,
            total_impulse_ns: self.total_impulse_ns,
            burn_time_s: self.burn_time_s,
            peak_thrust_n: self.peak_thrust_n,
            flags: &self.flags,
        }
    }
}

/// The four channels, on network time, with provenance.
#[derive(Clone, Debug, Default)]
pub(crate) struct Inputs {
    pub channels: HashMap<Channel, Vec<Sample>>,
    /// Main valve open (VB VALVE_STATE valve 0) times seen.
    pub valve_open_ms: Vec<i64>,
    /// An external board's (HTFP) tank PT: a second tank source, never merged
    /// into [`Channel::Tank`] (the Valve Board's).
    pub htfp_tank: Vec<Sample>,
    /// The external board's file says its PT is not the tank PT
    /// (`pressure_role` `chamber` or `off`, or `tank_pressure_disabled=1`).
    pub htfp_tank_disabled: bool,
    /// An external board's (HTFP) chamber PT: a second chamber source, never
    /// merged into [`Channel::Chamber`] (the DAQ's).
    pub htfp_chamber: Vec<Sample>,
    /// The external board's file says its PT is not the chamber PT
    /// (`pressure_role` other than `chamber`).
    pub htfp_chamber_disabled: bool,
    /// Valve Board tank PT sensor fault reports (F/S/I warnings) seen, network ms.
    pub vb_sensor_faults: Vec<i64>,
    /// The HTFP live stream's samples (`HTFP_LIVE`) per channel, held apart
    /// until [`Inputs::resolve_live`].
    pub htfp_live: HashMap<Channel, Vec<Sample>>,
    /// `HTFP_LIVE` rows without a KG50 value were seen (`kg50_absent`).
    pub htfp_live_kg50_missing: bool,
    /// An HTFP SD launch file with rows is merged: it replaces the live stream.
    pub htfp_sd_merged: bool,
    /// Why the HTFP SD file's KG50 counts as absent (`kg50_absent=1`, or no
    /// `kg50_v` rows), for the `kg50_absent` flag.
    pub kg50_absent_note: Option<String>,
}

impl Inputs {
    fn series(&self, channel: Channel) -> &[Sample] {
        self.channels
            .get(&channel)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    /// Adds one station telemetry row (any type; others are ignored).
    /// `values` may carry ±Inf over-range markers (TelemetryRow::marked_values).
    pub(crate) fn push_gs(
        &mut self,
        t_ms: i64,
        data_type: &str,
        sender: &str,
        values: &[Option<f64>],
    ) {
        if data_type == "VALVE_STATE" && sender == "VB" {
            if values.first().copied().flatten() == Some(1.0) {
                self.valve_open_ms.push(t_ms);
            }
            return;
        }
        if data_type == merge::HTFP_LIVE_TYPE && sender == merge::HTFP_LIVE_SENDER {
            for (channel, i) in merge::HTFP_LIVE_INDEX {
                match values.get(i).copied().flatten().filter(|v| v.is_finite()) {
                    Some(value) => self.htfp_live.entry(channel).or_default().push(Sample {
                        t_ms,
                        value,
                        source: Source::HtfpLive,
                    }),
                    None if channel == Channel::Kg50 => self.htfp_live_kg50_missing = true,
                    None => {}
                }
            }
            return;
        }
        let Some(channel) = Channel::from_gs(data_type, sender) else {
            return;
        };
        // ±Inf is kept as the over-range marker (compute() never integrates it).
        if let Some(value) = values.first().copied().flatten().filter(|v| !v.is_nan()) {
            self.channels.entry(channel).or_default().push(Sample {
                t_ms,
                value,
                source: Source::GsTelemetry,
            });
        }
    }
    /// Merges an external board's SD rows in after the DAQ's: for the load
    /// cells the order is DAQ SD, then the external board, then the station's
    /// telemetry; its PT (tank or chamber, by its `role`) stays a separate
    /// source.
    pub(crate) fn merge_external(
        &mut self,
        rows: Vec<(Channel, Sample)>,
        role: chamber_source::PressureRole,
    ) {
        self.htfp_tank_disabled |= role != chamber_source::PressureRole::OxTank;
        self.htfp_chamber_disabled = role != chamber_source::PressureRole::Chamber;
        self.htfp_sd_merged |= !rows.is_empty();
        let mut ext: HashMap<Channel, Vec<Sample>> = HashMap::new();
        for (channel, sample) in rows {
            match channel {
                Channel::Tank => self.htfp_tank.push(sample),
                Channel::Chamber => self.htfp_chamber.push(sample),
                _ => ext.entry(channel).or_default().push(sample),
            }
        }
        self.htfp_tank.sort_by_key(|s| s.t_ms);
        self.htfp_chamber.sort_by_key(|s| s.t_ms);
        for (channel, ext) in ext {
            let current = self.channels.remove(&channel).unwrap_or_default();
            let (sd, gs): (Vec<Sample>, Vec<Sample>) =
                current.into_iter().partition(|s| s.source == Source::DaqSd);
            let merged = merge::merge(&merge::merge(&sd, &ext), &gs);
            if !merged.is_empty() {
                self.channels.insert(channel, merged);
            }
        }
    }
    /// Folds the HTFP live stream in: its load cells as the lowest-priority
    /// source (filling only what every other source leaves uncovered), its PT
    /// as the HTFP tank or chamber trace. Nothing when an HTFP SD launch file
    /// is merged: the file replaces the live stream. Idempotent.
    pub(crate) fn resolve_live(&mut self) {
        let live = std::mem::take(&mut self.htfp_live);
        if self.htfp_sd_merged || live.is_empty() {
            return;
        }
        for channel in Channel::ALL {
            let Some(mut samples) = live.get(&channel).cloned() else {
                continue;
            };
            samples.sort_by_key(|s| s.t_ms);
            match channel {
                Channel::Tank => self.htfp_tank.extend(samples),
                Channel::Chamber => self.htfp_chamber.extend(samples),
                _ => {
                    let current = self.channels.remove(&channel).unwrap_or_default();
                    let merged = merge::merge(&current, &samples);
                    if !merged.is_empty() {
                        self.channels.insert(channel, merged);
                    }
                }
            }
        }
        self.htfp_tank.sort_by_key(|s| s.t_ms);
        self.htfp_chamber.sort_by_key(|s| s.t_ms);
        // The live PT carries one role: a chamber trace is no tank PT, and
        // the other way round.
        let (tank, chamber) = (
            live.contains_key(&Channel::Tank),
            live.contains_key(&Channel::Chamber),
        );
        self.htfp_tank_disabled |= chamber && !tank;
        self.htfp_chamber_disabled |= tank && !chamber;
    }
    /// Merges DAQ SD rows in, per channel, keeping the preferred source.
    pub(crate) fn merge_daq(&mut self, rows: Vec<(Channel, Sample)>) {
        let mut daq: HashMap<Channel, Vec<Sample>> = HashMap::new();
        for (channel, sample) in rows {
            daq.entry(channel).or_default().push(sample);
        }
        for channel in Channel::ALL {
            let gs = self.channels.remove(&channel).unwrap_or_default();
            let sd = daq.remove(&channel).unwrap_or_default();
            let merged = if channel.preferred() == Source::DaqSd {
                merge::merge(&sd, &gs)
            } else {
                merge::merge(&gs, &sd)
            };
            if !merged.is_empty() {
                self.channels.insert(channel, merged);
            }
        }
    }
}

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    Some(xs[xs.len() / 2])
}

/// The ignition reference: the first main-valve open with load-cell data
/// around it, else the first clear unloading of KG50 / load on KG1000
/// (minus the nominal ignition delay).
fn ignition(inputs: &Inputs) -> Option<(i64, &'static str)> {
    let k50 = inputs.series(Channel::Kg50);
    let k1k = inputs.series(Channel::Kg1000);
    let mut valves = inputs.valve_open_ms.clone();
    valves.sort();
    let near: Vec<i64> = valves
        .into_iter()
        .filter(|t| k50.iter().chain(k1k).any(|s| (s.t_ms - t).abs() < 5_000))
        .collect();
    // A capture can hold earlier main-valve openings with no burn (the valve self-test of the GSE procedure): the
    // ignition is the opening the load cells answer within 3 s (KG50 unloading or load on KG1000); without a clear
    // answer, the first opening as before.
    if let Some(&t) = near
        .iter()
        .find(|&&t| load_answers(k50, k1k, t))
        .or(near.first())
    {
        return Some((t, "main_valve_open"));
    }
    // Over-range markers carry no level for the unloading detection. Dense
    // series (the HTFP streams at 1 kHz) are looked at in 20 ms means.
    let sorted = detection_series(k50);
    for (i, &(t_s, value)) in sorted.iter().enumerate() {
        let before: Vec<f64> = sorted[..i]
            .iter()
            .rev()
            .take_while(|p| t_s - p.0 <= 3_000)
            .map(|p| p.1)
            .collect();
        if before.len() < 10 {
            continue;
        }
        let base = median(before).unwrap_or(value);
        let next: Vec<f64> = sorted[i..].iter().take(5).map(|p| p.1).collect();
        if next.len() == 5 && median(next).is_some_and(|m| m < base - 3.0) {
            let k1k_first = k1k
                .iter()
                .filter(|p| p.value.is_finite() && p.value > 20.0 && p.value < 600.0)
                .map(|p| p.t_ms)
                .min();
            let t = k1k_first.map_or(t_s, |k| k.min(t_s));
            return Some((t - 150, "load_cell_detected"));
        }
    }
    // No KG50 at all (an HTFP without a calibrated 50 kg cell): the first
    // clear load on KG1000, 20 kg over its level of the 3 s before.
    if sorted.is_empty() {
        let k = detection_series(k1k);
        for (i, &(t, _)) in k.iter().enumerate() {
            let before: Vec<f64> = k[..i]
                .iter()
                .rev()
                .take_while(|p| t - p.0 <= 3_000)
                .map(|p| p.1)
                .collect();
            if before.len() < 10 {
                continue;
            }
            let Some(base) = median(before) else { continue };
            let next: Vec<f64> = k[i..].iter().take(5).map(|p| p.1).collect();
            if next.len() == 5 && median(next).is_some_and(|m| m > base + 20.0 && m < base + 600.0)
            {
                return Some((t - 150, "load_cell_detected"));
            }
        }
    }
    None
}

/// A load-cell series for the burn detection: finite samples in time order,
/// in 20 ms means (at the first sample's time) when denser than that.
fn detection_series(series: &[Sample]) -> Vec<(i64, f64)> {
    let mut v: Vec<(i64, f64)> = series
        .iter()
        .filter(|s| s.value.is_finite())
        .map(|s| (s.t_ms, s.value))
        .collect();
    v.sort_by_key(|p| p.0);
    let span = v.last().map_or(0, |l| l.0) - v.first().map_or(0, |f| f.0);
    if (v.len() as i64) <= span / 20 + 1 {
        return v;
    }
    let mut out: Vec<(i64, f64)> = Vec::new();
    let mut bin: Option<(i64, i64, f64, u32)> = None;
    for (t, x) in v {
        match &mut bin {
            Some((index, _, sum, n)) if *index == t.div_euclid(20) => {
                *sum += x;
                *n += 1;
            }
            _ => {
                if let Some((_, at, sum, n)) = bin.take() {
                    out.push((at, sum / f64::from(n)));
                }
                bin = Some((t.div_euclid(20), t, x, 1));
            }
        }
    }
    if let Some((_, at, sum, n)) = bin {
        out.push((at, sum / f64::from(n)));
    }
    out
}

/// The load cells answer a main-valve opening at `t`: within 3 s the KG50 falls 3 kg below its median of the second
/// before, or the KG1000 reads more than 20 kg.
fn load_answers(k50: &[Sample], k1k: &[Sample], t: i64) -> bool {
    let before = median(
        k50.iter()
            .filter(|s| s.t_ms > t - 1_000 && s.t_ms <= t)
            .map(|s| s.value)
            .collect(),
    );
    let after: Vec<&Sample> = k50
        .iter()
        .filter(|s| s.t_ms > t && s.t_ms <= t + 3_000)
        .collect();
    let unloads = before.is_some_and(|b| {
        after
            .windows(5)
            .any(|w| median(w.iter().map(|s| s.value).collect()).is_some_and(|m| m < b - 3.0))
    });
    unloads
        || k1k
            .iter()
            .any(|s| s.t_ms > t && s.t_ms <= t + 3_000 && s.value > 20.0 && s.value < 1_200.0)
}

pub(crate) struct Meta {
    pub id: String,
    pub capture_id: Option<String>,
    pub capture_label: String,
    pub mode: String,
    pub simulated: bool,
    pub created_ms: i64,
}

/// Computes a report from the merged channels.
pub(crate) fn compute(inputs: &Inputs, meta: Meta) -> Result<BurnReport, String> {
    let resolved;
    let inputs = if inputs.htfp_live.is_empty() {
        inputs
    } else {
        resolved = {
            let mut copy = inputs.clone();
            copy.resolve_live();
            copy
        };
        &resolved
    };
    let (t0, ignition_source) =
        ignition(inputs).ok_or("no burn found (no valve open and no load-cell unloading)")?;
    // Over-range samples (±Inf markers) never enter the curve: a short
    // stretch is bridged by its neighbours, a longer one is a reported gap.
    let rel = |channel: Channel| -> Vec<(f64, f64)> {
        let mut v: Vec<(f64, f64)> = inputs
            .series(channel)
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS && s.value.is_finite())
            .map(|s| ((s.t_ms - t0) as f64 / 1000.0, s.value))
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v
    };
    let gaps = |channel: Channel| -> Vec<OverRangeGap> {
        let mut series: Vec<Sample> = inputs
            .series(channel)
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS)
            .copied()
            .collect();
        series.sort_by_key(|s| s.t_ms);
        over_range_gaps(&series)
    };
    let kg1000 = rel(Channel::Kg1000);
    let kg50 = rel(Channel::Kg50);
    if kg50.is_empty() && kg1000.is_empty() {
        return Err("no load-cell data around the burn".into());
    }
    let thrust = thrust::extract(&kg1000, &kg50, &thrust::Config::default())?;
    let mut flags = thrust.flags.clone();
    let kg50_absent = thrust.kg50_absent;
    if kg50_absent {
        let why = inputs.kg50_absent_note.clone().unwrap_or_else(|| {
            if inputs.htfp_live_kg50_missing {
                "the HTFP live stream has no KG50 (kg50_absent)".into()
            } else {
                "no KG50 samples around the burn".into()
            }
        });
        flags.push(Flag::new(
            "kg50_absent",
            "warn",
            format!("{why}: the thrust is g·KG1000 alone (no KG50 unloading term); the fill reading, propellant consumed, Isp, O/F and the model prediction are unavailable"),
        ));
    }
    let mut impulse_lower_bound = false;
    let mut over_range_gap_ms = 0i64;
    for (channel, name) in [(Channel::Kg1000, "KG1000"), (Channel::Kg50, "KG50")] {
        let gaps = gaps(channel);
        let bridged = gaps.iter().filter(|g| g.bridged()).count();
        if bridged > 0 {
            flags.push(Flag::new(
                &format!("{}_over_range_bridged", name.to_lowercase()),
                "info",
                format!("{name} was over range in {bridged} short stretch(es) (at most {OVER_RANGE_BRIDGE_MAX_SAMPLES} samples / {OVER_RANGE_BRIDGE_MAX_MS} ms each); the curve bridges them"),
            ));
        }
        let open: Vec<&OverRangeGap> = gaps.iter().filter(|g| !g.bridged()).collect();
        if !open.is_empty() {
            let ms: i64 = open.iter().map(|g| (g.end_ms - g.start_ms).max(1)).sum();
            over_range_gap_ms += ms;
            let high = open.iter().any(|g| !g.low);
            impulse_lower_bound |= high;
            let first = (open[0].start_ms - t0) as f64 / 1000.0;
            flags.push(Flag::new(
                &format!("{}_over_range", name.to_lowercase()),
                "bad",
                format!(
                    "{name} over range (beyond the ADC full scale) for {:.3} s in {} gap(s) from T{first:+.2} s: no data there{}",
                    ms as f64 / 1000.0,
                    open.len(),
                    if high { "; the total impulse is a lower bound" } else { "" }
                ),
            ));
        }
    }
    // One chamber PT per fire: the DAQ's when installed and healthy, else
    // the HTFP's (role chamber); the other is kept as the secondary trace.
    let with_markers = |series: &[Sample]| -> Vec<(f64, f64)> {
        let mut v: Vec<(f64, f64)> = series
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS && !s.value.is_nan())
            .map(|s| ((s.t_ms - t0) as f64 / 1000.0, s.value))
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v
    };
    let chamber_choice = chamber_source::select(
        &with_markers(inputs.series(Channel::Chamber)),
        &with_markers(&inputs.htfp_chamber),
        inputs.htfp_chamber_disabled,
        thrust.burn_end_s,
    );
    let (chamber_series, secondary_chamber_series) =
        if chamber_choice.source == chamber_source::HTFP {
            (&inputs.htfp_chamber[..], inputs.series(Channel::Chamber))
        } else {
            (inputs.series(Channel::Chamber), &inputs.htfp_chamber[..])
        };
    let finite = |series: &[Sample]| -> Vec<(f64, f64)> {
        with_markers(series)
            .into_iter()
            .filter(|(_, v)| v.is_finite())
            .collect()
    };
    let chamber_secondary_curve = if chamber_choice.secondary.is_some() {
        binned(&finite(secondary_chamber_series), 12.0)
    } else {
        Vec::new()
    };
    if chamber_choice.source == chamber_source::HTFP {
        flags.push(Flag::new(
            "chamber_pt_htfp",
            "info",
            format!("chamber pressure from the HTFP: {}", chamber_choice.reason),
        ));
    } else if chamber_choice.chamber_pt_suspect {
        flags.push(Flag::new(
            "chamber_pt_suspect",
            "info",
            format!("chamber pressure: {}", chamber_choice.reason),
        ));
    }
    let chamber_gaps = {
        let mut series: Vec<Sample> = chamber_series
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS)
            .copied()
            .collect();
        series.sort_by_key(|s| s.t_ms);
        over_range_gaps(&series)
    };
    if !chamber_gaps.is_empty() {
        let ms: i64 = chamber_gaps
            .iter()
            .map(|g| (g.end_ms - g.start_ms).max(1))
            .sum();
        flags.push(Flag::new(
            "chamber_over_range",
            "bad",
            format!(
                "chamber PT over range for {:.3} s (overpressure or sensor fault): its peak is a lower bound",
                ms as f64 / 1000.0
            ),
        ));
    }
    // One tank PT per fire: the Valve Board's when present and healthy,
    // else the HTFP's; the other is kept as the secondary trace.
    let vb_tank = rel(Channel::Tank);
    let htfp_tank: Vec<(f64, f64)> = inputs
        .htfp_tank
        .iter()
        .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS && s.value.is_finite())
        .map(|s| ((s.t_ms - t0) as f64 / 1000.0, s.value))
        .collect();
    let vb_faults = inputs
        .vb_sensor_faults
        .iter()
        .filter(|t| tank_source::fault_counts(**t, t0))
        .count();
    let tank_choice = tank_source::select(
        &vb_tank,
        &htfp_tank,
        vb_faults,
        inputs.htfp_tank_disabled,
        thrust.burn_end_s,
    );
    let (tank, secondary_tank) = if tank_choice.source == tank_source::HTFP {
        (htfp_tank, vb_tank)
    } else {
        (vb_tank, htfp_tank)
    };
    let tank_secondary_curve = if tank_choice.secondary.is_some() {
        binned(&secondary_tank, 12.0)
    } else {
        Vec::new()
    };
    if tank_choice.source == tank_source::HTFP {
        flags.push(Flag::new(
            "tank_pt_htfp",
            "info",
            format!("tank pressure from the HTFP: {}", tank_choice.reason),
        ));
    } else if tank_choice.tank_pt_suspect {
        flags.push(Flag::new(
            "tank_pt_suspect",
            "warn",
            format!("tank pressure: {}", tank_choice.reason),
        ));
    }
    let tank_at = median(
        tank.iter()
            .filter(|(t, _)| *t >= -1.5 && *t <= -0.05)
            .map(|p| p.1)
            .collect(),
    );
    let chamber_rel = finite(chamber_series);
    let chamber = (!chamber_rel.is_empty()).then(|| {
        let base = median(
            chamber_rel
                .iter()
                .filter(|(t, _)| *t < 0.0)
                .map(|p| p.1)
                .collect(),
        )
        .unwrap_or(0.0);
        let burn: Vec<f64> = chamber_rel
            .iter()
            .filter(|(t, _)| *t >= 0.0 && *t <= thrust.burn_end_s)
            .map(|p| p.1)
            .collect();
        let peak = burn.iter().copied().fold(f64::MIN, f64::max);
        let mean = if burn.is_empty() {
            0.0
        } else {
            burn.iter().sum::<f64>() / burn.len() as f64
        };
        let valid = !burn.is_empty() && peak - base > 5.0;
        Chamber {
            valid,
            peak_psi: (peak.max(0.0) * 10.0).round() / 10.0,
            mean_psi: (mean * 10.0).round() / 10.0,
        }
    });
    if chamber.as_ref().is_some_and(|c| !c.valid) {
        flags.push(Flag::new(
            "chamber_pt_invalid",
            "info",
            "chamber PT shows no pressure rise (disconnected or dead)",
        ));
    }
    let chamber_valid = chamber.as_ref().is_some_and(|c| c.valid);
    let tank_curve = binned(&tank, 12.0);
    let chamber_curve = if chamber_valid {
        binned(&chamber_rel, 12.0)
    } else {
        Vec::new()
    };
    let curve: Vec<[f64; 2]> = thrust.curve.iter().map(|(t, f)| [*t, *f]).collect();
    let thrust_trusted = !thrust.flags.iter().any(|f| f.code == "kg1000_no_load");
    let phases = detect_phases(&curve, &tank_curve, &chamber_curve, thrust_trusted);
    let tank_psi_max = {
        let mut bins: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
        for (t, v) in tank
            .iter()
            .filter(|(t, _)| *t >= -1.5 && *t <= thrust.burn_end_s.max(0.5))
        {
            bins.entry((*t / 0.1).floor() as i64).or_default().push(*v);
        }
        bins.into_values()
            .filter_map(median)
            .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
            .map(|p| (p * 10.0).round() / 10.0)
    };
    // Without KG50 there is no fill reading: nothing derived from it.
    let fill_kg = (!kg50_absent).then_some((thrust.kg50_pre_kg * 1000.0).round() / 1000.0);
    let fill_after_kg = (!kg50_absent).then_some((thrust.kg50_post_kg * 1000.0).round() / 1000.0);
    // The stand's ambient is not measured here: a standard 99 kPa site (the spec's test_ambient_pa).
    let predicted = tank_at
        .filter(|_| !kg50_absent)
        .and_then(|p| predict(thrust.kg50_pre_kg, p, 99_000.0));
    let consumed = thrust.kg50_pre_kg - thrust.kg50_post_kg;
    let consumed =
        (!kg50_absent && consumed > 0.05).then_some((consumed * 1000.0).round() / 1000.0);
    let isp = consumed.map(|m| (thrust.total_impulse_ns / (m * thrust::G) * 10.0).round() / 10.0);
    let tank_end = median(
        tank.iter()
            .filter(|(t, _)| *t >= thrust.burn_end_s && *t <= thrust.burn_end_s + 1.0)
            .map(|p| p.1)
            .collect(),
    );
    let (oxidizer, fuel, of_ratio) = if kg50_absent {
        (None, None, None)
    } else {
        split_propellant(thrust.kg50_pre_kg, consumed)
    };
    let count = |source: Source| {
        inputs
            .channels
            .values()
            .flatten()
            .filter(|s| s.source == source && (s.t_ms - t0).abs() <= POST_MS)
            .count()
    };
    let htfp_count = |source: Source| {
        count(source)
            + inputs
                .htfp_tank
                .iter()
                .chain(&inputs.htfp_chamber)
                .filter(|s| s.source == source && (s.t_ms - t0).abs() <= POST_MS)
                .count()
    };
    let htfp_rows = htfp_count(Source::HtfpSd);
    let htfp_live_rows = htfp_count(Source::HtfpLive);
    let coverage = Coverage {
        daq_sd: count(Source::DaqSd) > 0,
        gs_telemetry: count(Source::GsTelemetry) > 0,
        daq_rows: count(Source::DaqSd),
        gs_rows: count(Source::GsTelemetry),
        htfp_sd: htfp_rows > 0,
        htfp_rows,
        htfp_live: htfp_live_rows > 0,
        htfp_live_rows,
    };
    if !coverage.daq_sd && !coverage.htfp_sd {
        if coverage.htfp_live {
            flags.push(Flag::new("telemetry_only", "info", "computed from the station's live data alone (the HTFP live stream and any station telemetry); no DAQ or HTFP SD launch file has been merged yet"));
        } else {
            flags.push(Flag::new("telemetry_only", "info", "computed from the station telemetry alone; the DAQ SD launch file has not been merged yet"));
        }
    }
    let labels = |channel: Channel, series: &[Sample]| -> Vec<String> {
        let mut seen = [false; 4];
        let order = [
            Source::DaqSd,
            Source::HtfpSd,
            Source::GsTelemetry,
            Source::HtfpLive,
        ];
        for s in series
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS)
        {
            if let Some(i) = order.iter().position(|o| *o == s.source) {
                seen[i] = true;
            }
        }
        order
            .iter()
            .zip(seen)
            .filter(|(_, seen)| *seen)
            .map(|(source, _)| source.label(channel).to_owned())
            .collect()
    };
    let tank_series: &[Sample] = match tank_choice.source.as_str() {
        tank_source::HTFP => &inputs.htfp_tank,
        "none" => &[],
        _ => inputs.series(Channel::Tank),
    };
    let trace_sources = TraceSources {
        kg1000: labels(Channel::Kg1000, inputs.series(Channel::Kg1000)),
        kg50: labels(Channel::Kg50, inputs.series(Channel::Kg50)),
        tank: labels(Channel::Tank, tank_series),
        chamber: labels(Channel::Chamber, chamber_series),
    };
    if meta.simulated {
        flags.push(Flag::new(
            "simulated",
            "info",
            "HITL or simulator data: excluded from the motor fit by default",
        ));
    }
    let status = if coverage.daq_sd || coverage.htfp_sd {
        Status::Final
    } else {
        Status::Provisional
    };
    Ok(BurnReport {
        id: meta.id,
        capture_id: meta.capture_id,
        capture_label: meta.capture_label,
        status,
        simulated: meta.simulated,
        mode: meta.mode,
        created_ms: meta.created_ms,
        ignition_ms: t0,
        ignition_source: ignition_source.into(),
        total_impulse_ns: thrust.total_impulse_ns,
        burn_time_s: thrust.burn_time_s,
        peak_thrust_n: thrust.peak_thrust_n,
        average_thrust_n: thrust.average_thrust_n,
        impulse_sigma_ns: thrust.impulse_sigma_ns,
        flags: flags
            .iter()
            .filter(|f| f.severity != "info")
            .map(|f| f.code.clone())
            .collect(),
        curve,
        propellant_consumed_kg: consumed,
        isp_s: isp,
        fill_at_ignition_kg: fill_kg,
        fill_after_kg,
        tank_psi_at_ignition: tank_at.map(|p| (p * 10.0).round() / 10.0),
        tank_psi_end: tank_end.map(|p| (p * 10.0).round() / 10.0),
        burn_end_s: (thrust.burn_end_s * 1000.0).round() / 1000.0,
        oxidizer_kg: oxidizer,
        fuel_kg: fuel,
        of_ratio,
        chamber,
        coverage,
        quality_flags: flags,
        kg1000_impulse_ns: thrust.kg1000_impulse_ns,
        kg50_term_ns: thrust.kg50_term_ns,
        startup_fill_impulse_ns: thrust.startup_fill_impulse_ns,
        archive_id: None,
        tank_curve,
        chamber_curve,
        predicted,
        impulse_lower_bound,
        over_range_gap_s: over_range_gap_ms as f64 / 1000.0,
        tank_psi_max,
        phases: Some(phases),
        environment: Environment::from_burn(fill_kg, tank_at.map(|p| (p * 10.0).round() / 10.0)),
        tank_pressure_source: Some(tank_choice),
        tank_secondary_curve,
        chamber_pressure_source: Some(chamber_choice),
        chamber_secondary_curve,
        kg50_absent,
        trace_sources,
    })
}

/// (N2O, fuel, O/F) from the fill reading at ignition and the propellant
/// consumed: all the loaded N2O is taken as expelled, the rest of the mass
/// lost is fuel. Only a plausible split (fuel > 50 g, O/F 1..20) is given.
pub(crate) fn split_propellant(
    fill_kg: f64,
    consumed_kg: Option<f64>,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let round = |v: f64| (v * 1000.0).round() / 1000.0;
    let oxidizer = (fill_kg.is_finite() && fill_kg > 0.1).then_some(round(fill_kg));
    let Some((ox, consumed)) = oxidizer.zip(consumed_kg) else {
        return (oxidizer, None, None);
    };
    let fuel = consumed - ox;
    if fuel > 0.05 && (1.0..=20.0).contains(&(ox / fuel)) {
        (
            Some(ox),
            Some(round(fuel)),
            Some((ox / fuel * 100.0).round() / 100.0),
        )
    } else {
        (Some(ox), None, None)
    }
}

fn mode_is_simulated(mode_id: &str) -> bool {
    mode_id == "hitl" || crate::flight_sim_runtime::enabled() || crate::firmware_sim_mode::enabled()
}

/// A capture recorded from simulated firmware or the internal flight sim is simulated whatever its mode.
fn provenance_is_simulated(provenance: Option<&str>) -> bool {
    provenance.is_some_and(|p| p != "hardware")
}

// ------------------------------------------------------------------ store

#[derive(Default)]
struct Runtime {
    /// Live provisional reports by capture serial.
    live: BTreeMap<u64, BurnReport>,
    /// Capture serials already looked at live.
    seen: HashSet<u64>,
    /// Capture folders waiting for a (re)compute.
    queue: Vec<PathBuf>,
    scanned: bool,
    running: HashSet<PathBuf>,
}

static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(Default::default);

/// A DAQ SD launch file was attached to this capture folder, or the capture
/// was saved: recompute its report at the next tick. RAM only.
pub(crate) fn request_recompute(folder: &Path) {
    let mut rt = RUNTIME.lock().unwrap();
    if !rt.queue.iter().any(|f| f == folder) {
        rt.queue.push(folder.to_path_buf());
    }
}

/// The capture task saved a launch/HITL capture.
pub(crate) fn capture_saved(capture: &crate::recording_store::Capture, folder: &Path) {
    if !matches!(capture.kind, EventKind::Launch | EventKind::Hitl) {
        return;
    }
    RUNTIME.lock().unwrap().live.remove(&capture.serial);
    request_recompute(folder);
}

fn flight_folders(root: &Path) -> Vec<PathBuf> {
    [EventKind::Launch, EventKind::Hitl]
        .into_iter()
        .flat_map(|kind| {
            std::fs::read_dir(crate::recording_store::events_dir(root).join(kind.id()))
                .into_iter()
                .flatten()
                .flatten()
        })
        .map(|e| e.path())
        .filter(|p| p.join(MANIFEST_FILE).exists())
        .collect()
}

/// Once per second from the capture task: the live provisional report and
/// the queued folder recomputes.
pub(crate) fn tick(state: &Arc<AppState>, root: &Path) {
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    live_tick(state, now);
    let folders = {
        let mut rt = RUNTIME.lock().unwrap();
        if !rt.scanned {
            rt.scanned = true;
            // After a restart: captures with a DAQ file but no final report.
            for folder in flight_folders(root) {
                let has_daq = crate::recording_store::read_manifest(&folder).is_some_and(|m| {
                    m.board_sd.iter().any(|e| {
                        e.board == "DAQ"
                            || crate::recording_store::board_sd::EXTERNAL_BOARDS
                                .contains(&e.board.as_str())
                    })
                });
                let final_saved = read_report(&folder).is_some_and(|r| r.status == Status::Final);
                if has_daq && !final_saved && !rt.queue.contains(&folder) {
                    rt.queue.push(folder);
                }
            }
        }
        let queue = std::mem::take(&mut rt.queue);
        let mut start = Vec::new();
        for folder in queue {
            if rt.running.insert(folder.clone()) {
                start.push(folder);
            } else {
                rt.queue.push(folder);
            }
        }
        start
    };
    for folder in folders {
        let state = state.clone();
        tokio::spawn(async move {
            match recompute_folder(&state, &folder).await {
                Ok(Some(report)) => announce(&state, &report),
                Ok(None) => {}
                Err(error) => log::warn!("burn report for {}: {error}", folder.display()),
            }
            RUNTIME.lock().unwrap().running.remove(&folder);
        });
    }
}

fn announce(state: &AppState, report: &BurnReport) {
    let label = match report.status {
        Status::Provisional => "provisional",
        Status::Final => "final",
    };
    let message = format!(
        "Burn report ({label}{}): {:.2} ± {:.2} kN·s, burn {:.2} s, peak {:.2} kN — {}",
        if report.simulated { ", simulated" } else { "" },
        report.total_impulse_ns / 1000.0,
        report.impulse_sigma_ns / 1000.0,
        report.burn_time_s,
        report.peak_thrust_n / 1000.0,
        report.capture_label
    );
    log::info!("{message}");
    state.add_temporary_notification(message);
}

fn live_tick(state: &Arc<AppState>, now: i64) {
    let captures = state.recording_store.captures();
    for capture in captures
        .iter()
        .filter(|c| matches!(c.kind, EventKind::Launch | EventKind::Hitl))
    {
        let due = now >= capture.event_start_ms + LIVE_AFTER_START_MS
            || capture.event_end_ms.is_some_and(|end| now >= end);
        if !due || !RUNTIME.lock().unwrap().seen.insert(capture.serial) {
            continue;
        }
        let mut inputs = Inputs::default();
        {
            let cache = state.recent_telemetry_cache.lock().unwrap();
            // TEMPORARY (htfp_chamber_feed): the HTFP rows fed into the DAQ
            // chamber channel are not the DAQ chamber PT.
            for row in cache.iter().filter(|r| {
                r.timestamp_ms >= capture.window_start_ms
                    && !crate::htfp_chamber_feed::is_injected(r)
            }) {
                let values: Vec<Option<f64>> = row
                    .marked_values()
                    .iter()
                    .map(|v| v.map(f64::from))
                    .collect();
                inputs.push_gs(row.timestamp_ms, &row.data_type, &row.sender_id, &values);
            }
        }
        let meta = Meta {
            id: format!("live-{}", capture.serial),
            capture_id: None,
            capture_label: capture.label.clone(),
            mode: capture.station_mode.clone(),
            simulated: mode_is_simulated(&capture.station_mode)
                || provenance_is_simulated(capture.provenance.as_deref()),
            created_ms: now,
        };
        match compute(&inputs, meta) {
            Ok(report) => {
                announce(state, &report);
                RUNTIME.lock().unwrap().live.insert(capture.serial, report);
            }
            Err(error) => log::info!("no live burn report for {}: {error}", capture.label),
        }
    }
}

pub(crate) fn read_report(folder: &Path) -> Option<BurnReport> {
    serde_json::from_slice(&std::fs::read(folder.join(REPORT_FILE)).ok()?).ok()
}

fn report_id(kind: EventKind, folder_name: &str) -> String {
    format!("{}.{folder_name}", kind.id())
}

fn folder_for_id(root: &Path, id: &str) -> Option<PathBuf> {
    let (kind, name) = id.split_once('.')?;
    let kind =
        EventKind::from_id(kind).filter(|k| matches!(k, EventKind::Launch | EventKind::Hitl))?;
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(
        crate::recording_store::events_dir(root)
            .join(kind.id())
            .join(name),
    )
}

async fn read_capture_telemetry(db_path: &Path, inputs: &mut Inputs) -> anyhow::Result<()> {
    use sqlx::Row;
    let url = format!("sqlite://{}?mode=ro", db_path.display());
    let pool = sqlx::SqlitePool::connect(&url).await?;
    let over_range = if crate::over_range::table_has_column(&pool, "telemetry").await {
        "over_range"
    } else {
        "NULL"
    };
    // TEMPORARY (htfp_chamber_feed): not the fed HTFP chamber rows.
    let not_fed = crate::htfp_chamber_feed::sql_not_fed(&pool).await;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT COALESCE(source_timestamp_ms, timestamp_ms) AS t, data_type, COALESCE(sender_id,'') AS sender, \
         COALESCE(values_json,'[]') AS v, {over_range} AS over_range FROM telemetry WHERE data_type IN \
         ('LOADCELL_WEIGHT_KG','LOADCELL_50_WEIGHT_KG','PRESSURE_TRANSDUCER_CALIBRATED','COMBUSTION_CHAMBER_PRESSURE','VALVE_STATE','HTFP_LIVE') \
         {not_fed} ORDER BY t"
    )))
    .fetch_all(&pool)
    .await?;
    for row in rows {
        let mut values: Vec<Option<f64>> =
            serde_json::from_str(&row.get::<String, _>("v")).unwrap_or_default();
        let (mask, low) =
            crate::over_range::unpack(row.try_get::<Option<i64>, _>("over_range").ok().flatten());
        for (i, value) in values.iter_mut().enumerate().take(32) {
            if mask & (1 << i) != 0 {
                *value = Some(if low & (1 << i) != 0 {
                    f64::NEG_INFINITY
                } else {
                    f64::INFINITY
                });
            }
        }
        inputs.push_gs(
            row.get::<i64, _>("t"),
            &row.get::<String, _>("data_type"),
            &row.get::<String, _>("sender"),
            &values,
        );
    }
    // Valve Board tank PT sensor fault reports (F/S/I) and its untrusted
    // reading reports (U), as the station recorded them
    // (gse::overpressure::board_warning).
    let faults: Vec<i64> = sqlx::query_scalar(
        "SELECT timestamp_ms FROM alerts WHERE message LIKE 'Valve Board overpressure sensor%' OR message LIKE 'Valve Board overpressure reading untrusted%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    inputs.vb_sensor_faults.extend(faults);
    pool.close().await;
    Ok(())
}

/// Network-UTC rows of the external boards' (HTFP) attached files, and the
/// role of the board's PT (`chamber` when any file says so, else `off` when
/// any file turns the tank PT off, else `ox_tank`).
pub(crate) fn external_rows(
    folder: &Path,
    manifest: &Manifest,
) -> (Vec<(Channel, Sample)>, chamber_source::PressureRole) {
    use chamber_source::PressureRole;
    let mut rows = Vec::new();
    let mut role = PressureRole::OxTank;
    for entry in manifest
        .board_sd
        .iter()
        .filter(|e| crate::recording_store::board_sd::EXTERNAL_BOARDS.contains(&e.board.as_str()))
    {
        // Uploads were checked; an unreadable role counts as off.
        let file_role = entry.sd_format.as_ref().map_or(PressureRole::OxTank, |f| {
            f.pressure_role().unwrap_or(PressureRole::Off)
        });
        role = match (role, file_role) {
            (PressureRole::Chamber, _) | (_, PressureRole::Chamber) => PressureRole::Chamber,
            (PressureRole::Off, _) | (_, PressureRole::Off) => PressureRole::Off,
            _ => PressureRole::OxTank,
        };
        let dir = folder
            .join(crate::recording_store::board_sd::BOARD_SD_DIR)
            .join(&entry.board);
        for name in std::iter::once(&entry.file).chain(entry.lead_up_file.iter()) {
            match merge::read_external_csv(&dir.join(name)) {
                Ok(mut r) => rows.append(&mut r),
                Err(error) => log::warn!("burn report: cannot read {name}: {error}"),
            }
        }
    }
    (rows, role)
}

/// Why the external boards' (HTFP) files give no KG50, for the `kg50_absent`
/// flag: a file says `kg50_absent=1`, or it has no `kg50_v` rows (noted when
/// its `# seds-sd-records` line lists `kg50_v` anyway). None when a file has
/// `kg50_v` rows or no external file is attached.
pub(crate) fn external_kg50_note(
    folder: &Path,
    manifest: &Manifest,
    rows: &[(Channel, Sample)],
) -> Option<String> {
    use crate::recording_store::board_sd::{BOARD_SD_DIR, EXTERNAL_BOARDS};
    let entries: Vec<_> = manifest
        .board_sd
        .iter()
        .filter(|e| EXTERNAL_BOARDS.contains(&e.board.as_str()))
        .collect();
    if let Some(entry) = entries
        .iter()
        .find(|e| e.sd_format.as_ref().is_some_and(|f| f.kg50_absent))
    {
        return Some(format!(
            "{} declares no calibrated KG50 (kg50_absent=1)",
            entry.file
        ));
    }
    if entries.is_empty() || rows.iter().any(|(c, _)| *c == Channel::Kg50) {
        return None;
    }
    let entry = entries[0];
    let path = folder
        .join(BOARD_SD_DIR)
        .join(&entry.board)
        .join(&entry.file);
    Some(if merge::records_list(&path, "kg50_v") {
        format!(
            "{} lists kg50_v in its # seds-sd-records line but has no kg50_v rows: treated as kg50_absent",
            entry.file
        )
    } else {
        format!("{} has no kg50_v rows (no calibrated KG50)", entry.file)
    })
}

pub(crate) fn daq_rows(folder: &Path, manifest: &Manifest) -> Vec<(Channel, Sample)> {
    let mut rows = Vec::new();
    for entry in manifest.board_sd.iter().filter(|e| e.board == "DAQ") {
        let dir = folder
            .join(crate::recording_store::board_sd::BOARD_SD_DIR)
            .join("DAQ");
        for name in std::iter::once(&entry.file).chain(entry.lead_up_file.iter()) {
            match merge::read_daq_csv(&dir.join(name)) {
                Ok(mut r) => rows.append(&mut r),
                Err(error) => log::warn!("burn report: cannot read {name}: {error}"),
            }
        }
    }
    rows
}

/// Recomputes and saves the report of one capture folder. None when the
/// capture holds no burn or nothing changed.
pub(crate) async fn recompute_folder(
    state: &AppState,
    folder: &Path,
) -> anyhow::Result<Option<BurnReport>> {
    let supercharge = state.fill_targets_snapshot().nitrous.target_pressure_psi as f64;
    recompute_folder_in(
        &crate::recording_export::directory(state),
        folder,
        Some(supercharge),
    )
    .await
}

pub(crate) fn meta_for(manifest: &Manifest, folder_name: &str, now_ms: i64) -> Meta {
    Meta {
        id: report_id(manifest.event_type, folder_name),
        capture_id: Some(manifest.id.clone()),
        capture_label: manifest.label.clone(),
        mode: manifest.station_mode.clone(),
        simulated: manifest.simulated
            || mode_is_simulated(&manifest.station_mode)
            || provenance_is_simulated(manifest.provenance.as_deref()),
        created_ms: now_ms,
    }
}

/// [`recompute_folder`] with the fire archive under `data` and the
/// supercharge target given.
pub(crate) async fn recompute_folder_in(
    data: &Path,
    folder: &Path,
    supercharge_psi: Option<f64>,
) -> anyhow::Result<Option<BurnReport>> {
    let manifest = crate::recording_store::read_manifest(folder)
        .ok_or_else(|| anyhow::anyhow!("no manifest"))?;
    let mut inputs = Inputs::default();
    let db = folder.join(CAPTURE_FILE);
    if db.exists() {
        read_capture_telemetry(&db, &mut inputs).await?;
    }
    let folder_owned = folder.to_path_buf();
    let manifest_owned = manifest.clone();
    let (daq, (external, htfp_role), kg50_note) = tokio::task::spawn_blocking(move || {
        let external = external_rows(&folder_owned, &manifest_owned);
        let note = external_kg50_note(&folder_owned, &manifest_owned, &external.0);
        (daq_rows(&folder_owned, &manifest_owned), external, note)
    })
    .await?;
    inputs.merge_daq(daq);
    inputs.merge_external(external, htfp_role);
    inputs.kg50_absent_note = kg50_note;
    let folder_name = folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    let meta = meta_for(
        &manifest,
        &folder_name,
        crate::telemetry_task::get_current_timestamp_ms() as i64,
    );
    let mut report = match compute(&inputs, meta) {
        Ok(report) => report,
        Err(error) => {
            log::info!("no burn report for {}: {error}", folder.display());
            return Ok(None);
        }
    };
    let previous = read_report(folder);
    if previous.as_ref().is_some_and(|p| p.status == Status::Final)
        && report.status == Status::Provisional
    {
        return Ok(None); // never downgrade a final report
    }
    let plan = manifest
        .details
        .get("apogee_plan")
        .cloned()
        .filter(|v| !v.is_null());
    report.environment = std::mem::take(&mut report.environment).with_plan(plan.as_ref());
    report.archive_id =
        crate::fire_archive::ingest(data, &report, &manifest, plan, supercharge_psi)
            .map_err(|e| log::warn!("fire archive: {e}"))
            .ok();
    save(folder, &report)?;
    if let Some(choice) = &report.tank_pressure_source {
        // The capture shows the fire's tank PT source too.
        crate::recording_store::board_sd::set_detail(
            folder,
            "tank_pressure_source",
            serde_json::to_value(choice).unwrap_or_default(),
        )?;
    }
    if let Some(choice) = &report.chamber_pressure_source {
        // ... and its chamber PT source.
        crate::recording_store::board_sd::set_detail(
            folder,
            "chamber_pressure_source",
            serde_json::to_value(choice).unwrap_or_default(),
        )?;
    }
    if previous
        .is_some_and(|p| p.status == report.status && p.total_impulse_ns == report.total_impulse_ns)
    {
        return Ok(None); // unchanged: no second notification
    }
    Ok(Some(report))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("partial");
    std::fs::write(&tmp, bytes)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(tmp, path)
}

pub(crate) fn curve_csv(curve: &[[f64; 2]]) -> String {
    let mut out = String::from("t_s,thrust_n\n");
    for [t, f] in curve {
        out.push_str(&format!("{t:.3},{f:.1}\n"));
    }
    out
}

fn save(folder: &Path, report: &BurnReport) -> std::io::Result<()> {
    write_atomic(
        &folder.join(CURVE_FILE),
        curve_csv(&report.curve).as_bytes(),
    )?;
    write_atomic(
        &folder.join(REPORT_FILE),
        &serde_json::to_vec_pretty(report).unwrap_or_default(),
    )
}

pub(crate) fn list(root: &Path) -> Vec<BurnReport> {
    let mut out: Vec<BurnReport> = RUNTIME.lock().unwrap().live.values().cloned().collect();
    out.extend(flight_folders(root).iter().filter_map(|f| read_report(f)));
    out.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
    out
}

pub(crate) fn find(root: &Path, id: &str) -> Option<BurnReport> {
    if let Some(serial) = id.strip_prefix("live-").and_then(|s| s.parse::<u64>().ok()) {
        return RUNTIME.lock().unwrap().live.get(&serial).cloned();
    }
    read_report(&folder_for_id(root, id)?)
}

// ------------------------------------------------------------------ routes

async fn get_list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    let reports = tokio::task::spawn_blocking(move || list(&root))
        .await
        .unwrap_or_default();
    let summaries: Vec<_> = reports.iter().map(BurnReport::summary).collect();
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "reports": summaries })),
    )
        .into_response()
}

async fn get_one(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let root = crate::recording_export::directory(&state);
    match tokio::task::spawn_blocking(move || find(&root, &id))
        .await
        .ok()
        .flatten()
    {
        Some(report) => (
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json(report),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "No such burn report."})),
        )
            .into_response(),
    }
}

pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/burn_reports", axum::routing::get(get_list))
        .route("/api/burn_reports/{id}", axum::routing::get(get_one))
}
