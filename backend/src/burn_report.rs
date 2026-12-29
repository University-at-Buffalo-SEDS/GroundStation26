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
//! Each saved report feeds the fire archive as a pending record. A report is
//! simulated only when its data came from a simulated source (the capture's
//! provenance: simulated firmware or the flight sim); those are kept out of
//! the motor fit. The operating mode never makes a report simulated: HITL
//! fires on real hardware are real reports.
use crate::auth::Permission;
use crate::chamber_source;
use crate::motor_provider::Purpose;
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

mod capture_inputs;
pub(crate) mod channels;
#[cfg(test)]
mod channels_tests;
#[cfg(test)]
mod evidence;
#[cfg(test)]
mod htfp_only_tests;
mod ignition;
#[cfg(test)]
mod kg1000_range_tests;
pub(crate) mod marks;
#[cfg(test)]
mod marks_tests;
pub(crate) mod merge;
mod missing;
mod over_range;
pub(crate) mod phases;
#[cfg(test)]
pub(crate) mod phases_tests;
mod routes;
#[cfg(test)]
mod screen_tests;
#[cfg(test)]
mod setup_tests;
mod store;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod thrust;

use capture_inputs::read_capture_telemetry;
pub(crate) use capture_inputs::{daq_rows, external_kg50_note, external_rows};
pub(crate) use ignition::ignition_reference;
use ignition::{ignition, overloads};
pub(crate) use over_range::{
    OVER_RANGE_BRIDGE_MAX_MS, OVER_RANGE_BRIDGE_MAX_SAMPLES, OverRangeGap, over_range_gaps,
};
pub(crate) use routes::routes;
#[cfg(test)]
use store::RUNTIME;
use store::meta_for;
#[cfg(test)]
pub(crate) use store::recompute_folder_in;
pub(crate) use store::{
    capture_saved, curve_csv, find, forget_folder, hold_folders, list, read_report,
    recompute_running, report_capture_is_real, request_recompute, tick,
};

use merge::{Channel, Sample, Source};
use thrust::Flag;

pub(crate) const REPORT_FILE: &str = "burn_report.json";
pub(crate) const CURVE_FILE: &str = "burn_thrust.csv";
/// The merged samples at full rate with provenance ([`channels::samples_csv`]).
pub(crate) const SAMPLES_FILE: &str = "burn_samples.csv";
/// The live provisional report waits this long after the capture starts.
const LIVE_AFTER_START_MS: i64 = 40_000;
/// Telemetry before the ignition reference used for the pre-burn level.
const PRE_MS: i64 = 10_000;
/// Telemetry after it (the post-burn KG50 level needs ~12-20 s).
const POST_MS: i64 = 30_000;
/// The flag of a report whose recording lacks a part of the burn.
pub(crate) const INCOMPLETE: &str = "burn_not_fully_recorded";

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
    /// The motor provider's prediction for this fill and tank pressure, for the overlay.
    #[serde(default)]
    pub predicted: Option<Predicted>,
    /// Why there is no prediction (no fill reading, no grain, FlightForge refused, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_unavailable: Option<String>,
    /// The motor setup (provider, motor file, grain) stamped into the capture at its start, or (no stamp) the one
    /// configured when the report was computed for the recording's purpose (docs/motor-provider.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motor_setup: Option<crate::motor_provider::Setup>,
    /// A thrust load cell was over range (beyond the ADC's full scale) for
    /// longer than can be bridged inside the burn: the impulse is a lower
    /// bound (above +full scale) or unknown there.
    #[serde(default)]
    pub impulse_lower_bound: bool,
    /// Why the report lacks a part of the burn (the data ended during it),
    /// for the top of the report: then `total_impulse_ns`, `burn_time_s` and
    /// `peak_thrust_n` are lower bounds, the curve stops at the last reading,
    /// nothing after the burn is given, and the burn never serves the motor
    /// fit (`impulse_lower_bound`). Absent: the whole burn was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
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
    /// Where the measured thrust comes from (`load_cell`) and its label.
    #[serde(default)]
    pub measured_thrust_source: String,
    #[serde(default)]
    pub measured_thrust_label: String,
    /// The model prediction against the measured burn (impulse, burn time,
    /// liquid and vapour burn, transition, peak), with the error.
    #[serde(default)]
    pub comparison: Vec<crate::motor_prediction::ComparisonRow>,
    /// Per channel (`kg1000`, `kg50`, `tank`, `chamber`): the rows each
    /// source supplied, the effective sample rate and the gaps no source
    /// covers (`channels.rs`). Empty for reports made before it existed.
    #[serde(default)]
    pub channels: Vec<channels::ChannelRecord>,
    /// Load-cell readings marked unreliable for this fire in the fire archive
    /// and left out (`marks.rs`, flag `readings_marked_unreliable`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreliable_readings: Vec<marks::UnreliableReadings>,
    /// The merged samples at full rate with provenance
    /// ([`channels::samples_csv`]); written beside the report, never served
    /// inside it.
    #[serde(skip)]
    pub samples_csv: Option<String>,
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

/// The motor provider's prediction of a burn (docs/motor-provider.md): FlightForge or the built-in hybrid motor
/// model (docs/hybrid-motor-model.md section 7), with the motor file and grain it burned.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
    /// The model's liquid and vapour burn times and the liquid→vapour
    /// transition from ignition (thrust 5 % of peak), s.
    #[serde(default)]
    pub liquid_burn_s: Option<f64>,
    #[serde(default)]
    pub vapor_burn_s: Option<f64>,
    #[serde(default)]
    pub transition_s: Option<f64>,
    /// `flightforge` or `built-in`, and its label ("FlightForge 0.1.0", "Built-in model"). Absent in reports saved
    /// before providers existed (the built-in model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    /// The motor file burned and the SHA-256 that identifies its version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motor_file: Option<crate::motor_provider::MotorFile>,
    /// Where `grain` came from: `record`, `setting` or `motor_file_default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grain_source: Option<String>,
}

/// The provider's burn for a fill reading and an ignition tank pressure (saturated N2O) with the motor for
/// `purpose` (the recording's), or why there is none.
pub(crate) fn predict(
    fill_kg: f64,
    tank_psig: f64,
    ambient_pa: f64,
    purpose: Purpose,
) -> Result<Predicted, String> {
    use crate::apogee_planner::hybrid;
    if !(tank_psig > 20.0) {
        return Err("No tank pressure at ignition for a prediction.".into());
    }
    let tank_c = hybrid::tsat((tank_psig + 14.696) * hybrid::PSI) - 273.15;
    predict_for(fill_kg, tank_c, 0.0, None, ambient_pa, purpose)
}

/// The provider's burn for archived conditions: fill reading, tank temperature, supercharge and the grain the
/// record names (None: the Motor grain setting, else the motor file's default), or why there is none
/// (docs/motor-provider.md).
pub(crate) fn predict_for(
    fill_kg: f64,
    tank_c: f64,
    supercharge_psig: f64,
    grain: Option<&str>,
    ambient_pa: f64,
    purpose: Purpose,
) -> Result<Predicted, String> {
    let q = crate::motor_provider::BurnQuery {
        fill_kg,
        tank_c,
        supercharge_psig,
        ambient_pa,
        record_grain: grain.map(str::to_owned),
    };
    crate::motor_provider::predict_for_purpose(&q, purpose)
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
    /// The station's raw load-cell rows (`KG1000` / `KG50` from the DAQ,
    /// ADC-pin volts) by source time: they give the capture's own volts-to-kg
    /// calibration ([`merge::VoltsMap`]) for DAQ SD volts records.
    pub telemetry_volts: HashMap<Channel, Vec<(i64, f64)>>,
    /// The calibration used for each channel's DAQ SD volts records.
    pub volts_maps: HashMap<Channel, merge::VoltsMap>,
    /// DAQ SD volts records left out because no linear station calibration
    /// could be fitted from the capture.
    pub volts_unmapped: HashMap<Channel, usize>,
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
    /// The load the DAQ's 1000 kg cell is rated for (kg), and the HTFP's
    /// (station parameters `kg1000_rated_kg`, `htfp_kg1000_rated_kg`). A
    /// reading above its cell's rating is left out and named; None: not
    /// known, no reading is left out for its height.
    pub kg1000_rated_kg: Option<f64>,
    pub htfp_kg1000_rated_kg: Option<f64>,
    /// The KG1000 spike test's share and floor (station parameters
    /// `kg1000_spike_ratio`, `kg1000_spike_floor_kg`); None: the defaults in
    /// [`thrust::Config`].
    pub kg1000_spike_ratio: Option<f64>,
    pub kg1000_spike_floor_kg: Option<f64>,
    /// The fire archive's marks of unreliable readings (`marks.rs`): those of
    /// the record whose ignition matches the burn's are applied.
    pub marks: Vec<marks::FireMarks>,
}

impl Inputs {
    fn series(&self, channel: Channel) -> &[Sample] {
        self.channels
            .get(&channel)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    /// The ratings of both 1000 kg cells as the station's parameters say now.
    pub(crate) fn set_station_ratings(&mut self) {
        use crate::station_parameters as sp;
        let rated = |id| Some(sp::value(id)).filter(|v| v.is_finite() && *v > 0.0);
        self.kg1000_rated_kg = rated(sp::KG1000_RATED_KG);
        self.htfp_kg1000_rated_kg = rated(sp::HTFP_KG1000_RATED_KG);
        self.kg1000_spike_ratio = rated(sp::KG1000_SPIKE_RATIO);
        self.kg1000_spike_floor_kg = rated(sp::KG1000_SPIKE_FLOOR_KG);
    }
    /// The thrust extraction's settings for these inputs: no upper end (the
    /// readings above a rating come marked +∞), the spike test's share and
    /// floor from the station's parameters.
    pub(crate) fn thrust_config(&self) -> thrust::Config {
        let d = thrust::Config::default();
        thrust::Config {
            kg1000_valid: (d.kg1000_valid.0, f64::INFINITY),
            spike_ratio: self.kg1000_spike_ratio.unwrap_or(d.spike_ratio),
            spike_floor_kg: self.kg1000_spike_floor_kg.unwrap_or(d.spike_floor_kg),
            ..d
        }
    }
    /// [`Inputs::thrust_config`] for the burn with ignition reference `t0`:
    /// with the KG1000 spans marked unreliable for that fire.
    pub(crate) fn thrust_config_at(&self, t0: i64) -> thrust::Config {
        let marks = marks::for_burn(&self.marks, t0);
        thrust::Config {
            marked_kg1000: marks::spans(&marks, marks::KG1000),
            ..self.thrust_config()
        }
    }
    /// The rated load of the 1000 kg cell a reading came from.
    pub(crate) fn kg1000_rating(&self, source: Source) -> Option<f64> {
        match source {
            Source::HtfpSd | Source::HtfpLive => self.htfp_kg1000_rated_kg,
            _ => self.kg1000_rated_kg,
        }
    }
    /// The KG1000 readings: finite and not above their cell's rating.
    fn kg1000_readings(&self) -> Vec<Sample> {
        self.series(Channel::Kg1000)
            .iter()
            .filter(|s| {
                s.value.is_finite() && self.kg1000_rating(s.source).is_none_or(|r| s.value <= r)
            })
            .copied()
            .collect()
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
        if sender == "DAQ" {
            let raw = match data_type {
                "KG1000" => Some(Channel::Kg1000),
                "KG50" => Some(Channel::Kg50),
                _ => None,
            };
            if let Some(channel) = raw {
                if let Some(v) = values.first().copied().flatten().filter(|v| v.is_finite()) {
                    self.telemetry_volts
                        .entry(channel)
                        .or_default()
                        .push((t_ms, v));
                }
                return;
            }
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
            let (volts, mut sd): (Vec<Sample>, Vec<Sample>) = daq
                .remove(&channel)
                .unwrap_or_default()
                .into_iter()
                .partition(|s| s.source == Source::DaqSdVolts);
            if !volts.is_empty() {
                let raw = self
                    .telemetry_volts
                    .get(&channel)
                    .map_or(&[][..], Vec::as_slice);
                match merge::VoltsMap::fit(raw, &gs) {
                    Some(map) => {
                        self.volts_maps.insert(channel, map);
                        sd.extend(volts.into_iter().map(|s| Sample {
                            value: map.apply(s.value),
                            source: Source::DaqSd,
                            ..s
                        }));
                    }
                    None => {
                        *self.volts_unmapped.entry(channel).or_default() += volts.len();
                    }
                }
            }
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

#[derive(Clone)]
pub(crate) struct Meta {
    pub id: String,
    pub capture_id: Option<String>,
    pub capture_label: String,
    pub mode: String,
    pub simulated: bool,
    pub created_ms: i64,
    /// The capture's motor setup stamp (None: no capture, or one from before stamps).
    pub motor_setup: Option<crate::motor_provider::Setup>,
}

/// Computes a report from the merged channels; the prediction and `motor_setup` follow the recording's purpose
/// and stamp (`motor_provider::review_purpose`, `review_setup`), never the station's mode now.
pub(crate) fn compute(inputs: &Inputs, mut meta: Meta) -> Result<BurnReport, String> {
    let stamp = meta.motor_setup.take();
    let purpose = crate::motor_provider::review_purpose(Some(&meta.mode), stamp.as_ref());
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
    let (t0, ignition_source) = ignition(inputs).ok_or_else(|| {
        // Only the cells tell a fire from a valve test.
        let blind = inputs.series(Channel::Kg50).is_empty() && inputs.kg1000_readings().is_empty();
        if blind && !inputs.valve_open_ms.is_empty() {
            missing::NO_LOAD_CELLS
        } else {
            missing::NO_BURN
        }
    })?;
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
    // KG1000 readings above their cell's rated load are not trusted: they go
    // to the curve as rails (+∞), left out like a clamp.
    let kg1000: Vec<(f64, f64, Option<f64>)> = {
        let mut v: Vec<(f64, f64, Option<f64>)> = inputs
            .series(Channel::Kg1000)
            .iter()
            .filter(|s| s.t_ms >= t0 - PRE_MS && s.t_ms <= t0 + POST_MS && s.value.is_finite())
            .map(|s| {
                let rated = inputs.kg1000_rating(s.source).filter(|r| s.value > *r);
                ((s.t_ms - t0) as f64 / 1000.0, s.value, rated)
            })
            .collect();
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        v
    };
    let above_rating = overloads(&kg1000);
    let kg1000: Vec<(f64, f64)> = kg1000
        .iter()
        .map(|&(t, v, above)| (t, if above.is_some() { f64::INFINITY } else { v }))
        .collect();
    // Readings marked unreliable for this fire (marks.rs) are left out.
    let unreliable_readings = marks::for_burn(&inputs.marks, t0);
    let kg50_marked = marks::spans(&unreliable_readings, marks::KG50);
    let mut kg50 = rel(Channel::Kg50);
    kg50.retain(|p| !marks::marked(&kg50_marked, p.0));
    if kg50.is_empty() && kg1000.is_empty() {
        return Err(missing::NO_LOAD_CELLS.into());
    }
    let cfg = inputs.thrust_config_at(t0);
    let thrust = thrust::extract(&kg1000, &kg50, &cfg)?;
    let incomplete = (!thrust.incomplete.is_empty()).then(|| {
        format!(
            "Not the whole burn was recorded: {}. Total impulse, burn time and peak thrust are at least the values shown.",
            thrust.incomplete.join("; ")
        )
    });
    // First: it decides how everything below is read.
    let mut flags: Vec<Flag> = incomplete
        .iter()
        .map(|why| Flag::new(INCOMPLETE, "bad", why.clone()))
        .chain(thrust.flags.clone())
        .chain(marks::flag(
            &unreliable_readings,
            marks::not_applied(&inputs.marks, t0),
            |channel| {
                let series = if channel == marks::KG50 {
                    rel(Channel::Kg50)
                } else {
                    kg1000.clone()
                };
                series
                    .iter()
                    .map(|p| p.0)
                    .filter(|t| *t >= -1.0 && *t <= cfg.end_s)
                    .collect()
            },
        ))
        .collect();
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
    let mut impulse_lower_bound = incomplete.is_some();
    if let Some(&(first, _, rated)) = above_rating.first() {
        let highest = above_rating.iter().map(|p| p.1).fold(f64::MIN, f64::max);
        let in_burn = above_rating
            .iter()
            .any(|p| p.0 >= 0.0 && p.0 <= thrust.burn_end_s);
        impulse_lower_bound |= in_burn;
        flags.push(Flag::new(
            "kg1000_above_rating",
            if in_burn { "bad" } else { "warn" },
            format!(
                "The load on the 1000 kg cell rose above its rated {rated:.0} kg: {} reading(s) above it were left out (highest {highest:.0} kg, first at T{first:+.2} s) because above its rating the cell's reading is not trusted (Settings > Ground Station, load cells){}",
                above_rating.len(),
                if in_burn { "; the total impulse and the peak thrust are lower bounds" } else { "" }
            ),
        ));
    }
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
    let mut phases = detect_phases(&curve, &tank_curve, &chamber_curve, thrust_trusted);
    if incomplete.is_some() {
        phases = without_end(phases);
    }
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
    let fill_after_kg = (!kg50_absent && !thrust.kg50_post_unmeasured)
        .then_some((thrust.kg50_post_kg * 1000.0).round() / 1000.0);
    // The stand's ambient is not measured here: a standard 99 kPa site (the spec's test_ambient_pa).
    let prediction = match tank_at {
        _ if kg50_absent => Err("No fill reading (no 50 kg cell) for a prediction.".to_owned()),
        Some(p) => predict(thrust.kg50_pre_kg, p, 99_000.0, purpose),
        None => Err("No tank pressure at ignition for a prediction.".to_owned()),
    };
    let (predicted, predicted_unavailable) = match prediction {
        Ok(p) => (Some(p), None),
        Err(why) => (None, Some(why)),
    };
    let consumed = thrust.kg50_pre_kg - thrust.kg50_post_kg;
    let consumed = (fill_after_kg.is_some() && consumed > 0.05)
        .then_some((consumed * 1000.0).round() / 1000.0);
    let isp = consumed
        .filter(|_| incomplete.is_none())
        .map(|m| (thrust.total_impulse_ns / (m * thrust::G) * 10.0).round() / 10.0);
    let tank_end = median(
        tank.iter()
            .filter(|(t, _)| {
                incomplete.is_none() && *t >= thrust.burn_end_s && *t <= thrust.burn_end_s + 1.0
            })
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
    let window = (t0 - PRE_MS, t0 + POST_MS);
    let burn_window = (t0, t0 + (thrust.burn_end_s.max(0.5) * 1000.0) as i64);
    let merged: [(Channel, &[Sample]); 4] = [
        (Channel::Kg1000, inputs.series(Channel::Kg1000)),
        (Channel::Kg50, inputs.series(Channel::Kg50)),
        // A tank PT judged absent (a long hole) is still recorded, with its gaps.
        (
            Channel::Tank,
            if tank_series.is_empty() {
                inputs.series(Channel::Tank)
            } else {
                tank_series
            },
        ),
        (Channel::Chamber, chamber_series),
    ];
    let (channel_records, gap_flag) = channels::for_report(&merged, t0, window, burn_window);
    flags.extend(gap_flag);
    for (channel, n) in &inputs.volts_unmapped {
        flags.push(Flag::new(
            "sd_volts_uncalibrated",
            "info",
            format!(
                "{n} DAQ SD {} rows recorded as volts were left out: the capture has no linear station calibration to convert them",
                channels::label(*channel)
            ),
        ));
    }
    let samples_csv = Some(channels::samples_csv(&merged, t0, window));
    if meta.simulated {
        flags.push(Flag::new(
            "simulated",
            "info",
            "Simulated data source (simulated firmware or flight sim): excluded from the motor fit by default",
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
        predicted_unavailable,
        motor_setup: None,
        impulse_lower_bound,
        incomplete,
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
        measured_thrust_source: String::new(),
        measured_thrust_label: String::new(),
        comparison: Vec::new(),
        channels: channel_records,
        unreliable_readings,
        samples_csv,
    }
    .with_motor_setup(crate::motor_provider::review_setup(stamp, purpose))
    .with_comparison())
}

impl BurnReport {
    /// Stamps the motor setup (the capture's, or the one configured now) and
    /// flags a prediction made with another provider, motor file version or
    /// grain (`motor_setup_mismatch`, docs/motor-provider.md).
    pub(crate) fn with_motor_setup(mut self, setup: crate::motor_provider::Setup) -> Self {
        const CODE: &str = "motor_setup_mismatch";
        self.quality_flags.retain(|f| f.code != CODE);
        self.flags.retain(|c| c != CODE);
        if let Some(why) = self
            .predicted
            .as_ref()
            .and_then(|p| crate::motor_provider::mismatch(&setup, p))
        {
            self.quality_flags.push(Flag::new(CODE, "warn", why));
            self.flags.push(CODE.into());
        }
        self.motor_setup = Some(setup);
        self
    }

    /// The measured-thrust label and the prediction against the measured
    /// burn (a report saved before they existed gets them when read).
    pub(crate) fn with_comparison(mut self) -> Self {
        // A lower bound is no measurement to hold a prediction against.
        let whole = |v: f64| self.incomplete.is_none().then_some(v);
        use crate::motor_prediction::measured::comparison_row;
        self.measured_thrust_source = crate::motor_prediction::SOURCE_LOAD_CELL.into();
        self.measured_thrust_label = if self.kg50_absent {
            "Measured: 1000 kg thrust cell (KG1000 alone)".into()
        } else {
            "Measured: load cells (KG1000 and the KG50 unloading)".into()
        };
        let Some(p) = &self.predicted else {
            self.comparison = Vec::new();
            return self;
        };
        let ph = self.phases.as_ref();
        self.comparison = vec![
            comparison_row(
                "total_impulse_ns",
                "Total impulse",
                "N·s",
                Some(p.impulse_ns),
                whole(self.total_impulse_ns),
            ),
            comparison_row(
                "burn_time_s",
                "Burn time",
                "s",
                Some(p.burn_time_s),
                whole(self.burn_time_s),
            ),
            comparison_row(
                "liquid_burn_s",
                "Liquid burn",
                "s",
                p.liquid_burn_s,
                ph.and_then(|x| x.liquid_burn_s),
            ),
            comparison_row(
                "vapour_burn_s",
                "Vapour burn",
                "s",
                p.vapor_burn_s,
                ph.and_then(|x| x.vapor_burn_s),
            ),
            comparison_row(
                "transition_s",
                "Liquid → vapour (from ignition)",
                "s",
                p.transition_s,
                ph.and_then(|x| Some(x.transition_s? - x.ignition_s?)),
            ),
            comparison_row(
                "peak_thrust_n",
                "Peak thrust",
                "N",
                Some(p.peak_thrust_n),
                whole(self.peak_thrust_n),
            ),
        ];
        self
    }
}

/// The phases of a burn whose end was not recorded: nothing about its end.
pub(crate) fn without_end(mut p: phases::BurnPhases) -> phases::BurnPhases {
    p.burnout_s = None;
    p.total_burn_s = None;
    p.vapor_burn_s = None;
    p.vapor_impulse_ns = None;
    p.liquid_impulse_fraction = None;
    p.vapor_avg_thrust_n = None;
    p.markers.retain(|m| m.kind != "burnout");
    p.notes
        .push("the recording does not hold the whole burn: no burnout".into());
    p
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

/// A capture recorded from simulated firmware or the flight sim is simulated
/// whatever its mode; any mode on hardware (HITL included) is real.
fn provenance_is_simulated(provenance: Option<&str>) -> bool {
    crate::flight_review::labels::provenance_simulated(provenance)
}
