//! Fire archive: one protected record per motor burn, for the motor-model fit
//! (docs/apogee-planner.md section 9).
//!
//! `<data>/fire_archive/<id>/fire.json` + `thrust.csv`, outside the rolling
//! store and the event captures, never deleted automatically. Records come
//! from burn reports (pending review), from the seeds shipped with the
//! station or from an administrator's import. Only records an administrator
//! accepted, that are not excluded, not simulated and show a burn, enter the
//! fit ([`fit_inputs`]).
//!
//! **Which captures are fires.** A record is simulated only when its data
//! came from a simulated source (the capture's provenance: simulated firmware
//! or the flight sim). The station mode never decides it: a fire run with the
//! station in HITL mode on the real boards and sensors (provenance
//! `hardware`) is a real test fire, labelled "Test fire" like one run in test
//! fire mode. A record without a burn (total impulse under
//! [`MIN_BURN_IMPULSE_NS`] or peak thrust under [`MIN_BURN_PEAK_N`]) is no
//! fire: it is rejected by the station with the reason "no burn detected"
//! (`burn_detected` false).
//!
//! **Times.** `ignition_ms` is the burn's ignition in epoch ms on the
//! capture's timeline, which is network time (the clock behind
//! `GET /api/network_time` and the header's NETWORK TIME). The station builds
//! no date or time text for a fire: clients format `ignition_ms` in local
//! network time.
use crate::auth::Permission;
use crate::burn_report::{BurnReport, Environment, phases::BurnPhases, thrust::Flag};
use crate::state::AppState;
use axum::{
    Json,
    body::Bytes,
    extract::{Path as AxPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const DIR: &str = "fire_archive";
const RECORD_FILE: &str = "fire.json";
const CURVE_FILE: &str = "thrust.csv";
const TANK_FILE: &str = "tank.csv";
const CHAMBER_FILE: &str = "chamber.csv";
/// The burn's merged samples at full rate with provenance
/// (`burn_report::channels::samples_csv`).
const SAMPLES_FILE: &str = "samples.csv";
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Review {
    /// `pending`, `accepted` or `rejected`.
    pub status: String,
    pub exclude_from_fit: bool,
    /// Why the record was accepted or rejected (the review route's reason,
    /// "no burn detected", an upgrade's note).
    pub reason: String,
    pub notes: String,
    pub reviewed_by: Option<String>,
    pub reviewed_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FireRecord {
    pub id: String,
    pub label: String,
    /// `YYYY-MM-DD` (UTC), kept for older clients; `ignition_ms` is the time.
    pub date: String,
    /// The ignition, epoch ms in network time (None: not known, e.g. an import).
    pub ignition_ms: Option<i64>,
    /// `seed`, `burn_report` or `import`.
    pub source: String,
    pub burn_report_id: Option<String>,
    pub capture_id: Option<String>,
    /// The station's fill reading at ignition (KG50, GS calibration).
    pub fill_kg: Option<f64>,
    pub fill_before_kg: Option<f64>,
    pub fill_after_kg: Option<f64>,
    pub tank_psi_at_ignition: Option<f64>,
    pub tank_temp_c: Option<f64>,
    pub supercharge_psi: Option<f64>,
    pub ambient_c: Option<f64>,
    pub weather: Option<serde_json::Value>,
    pub impulse_ns: Option<f64>,
    pub impulse_sigma_ns: Option<f64>,
    pub burn_time_s: Option<f64>,
    pub peak_thrust_n: Option<f64>,
    pub chamber_valid: bool,
    pub result: Option<String>,
    pub applied_plan: Option<serde_json::Value>,
    pub quality_flags: Vec<Flag>,
    pub simulated: bool,
    /// Grain the motor burned (a name in the hybrid motor spec's `grains`); None = the spec's fire default.
    pub grain: Option<String>,
    /// Fuel burned (grain weighed before and after), kg: lets the fit adjust the regression law.
    pub fuel_used_kg: Option<f64>,
    pub review: Review,
    /// Highest ox tank pressure around the burn and the chamber pressure peak, psig.
    pub tank_psi_max: Option<f64>,
    pub chamber_peak_psi: Option<f64>,
    /// The burn's phases (`burn_report/phases.rs`), stored with the detector
    /// version that found them; recomputed from the stored traces when the
    /// detector changes ([`refresh_derived`]).
    pub phases: Option<BurnPhases>,
    /// Per channel: rows per source (SD or radio), effective sample rate,
    /// gap spans and whether a gap overlaps the burn
    /// (`burn_report::channels`, docs/apogee-planner.md section 9.1).
    pub channels: Vec<crate::burn_report::channels::ChannelRecord>,
    /// A gap with no data from any source overlaps the burn on some channel.
    pub gap_overlaps_burn: bool,
    /// Load-cell readings of this fire known to be wrong, each span with its
    /// reason (s from the burn report's ignition reference): the burn report
    /// of any recording of this fire leaves them out (`burn_report/marks.rs`,
    /// docs/apogee-planner.md section 8.2). Needs `ignition_ms`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreliable_readings: Vec<crate::burn_report::marks::UnreliableReadings>,
    /// Served only: whether the fit uses this record now.
    #[serde(skip_deserializing)]
    pub in_fit: bool,
    /// Served only: whether the record shows a burn ([`MIN_BURN_IMPULSE_NS`]).
    #[serde(skip_deserializing)]
    pub burn_detected: bool,
    /// Served only: the conditions at the fire, from the record's fields.
    #[serde(skip_deserializing)]
    pub environment: Environment,
    /// Served only: "Accepted", "Rejected" or "Pending review".
    #[serde(skip_deserializing)]
    pub status_label: String,
    /// Served only: the station's plain-language reason for the status, in
    /// sentence case (`review.reason` is the stored text).
    #[serde(skip_deserializing)]
    pub reason: String,
}

impl FireRecord {
    /// The conditions at the fire: the measured N2O temperature, else the
    /// saturation temperature of the ignition tank pressure; the ambient from
    /// the record (`ambient_c`, the weather's surface pressure).
    pub(crate) fn conditions(&self) -> Environment {
        let mut e = Environment::from_burn(self.fill_kg, self.tank_psi_at_ignition);
        if let Some(t) = self.tank_temp_c {
            e.n2o_temp_c = Some(t);
            e.n2o_temp_source = Some("measured".into());
        }
        e.ambient_c = self.ambient_c.or_else(|| {
            self.weather
                .as_ref()
                .and_then(|w| w["surface_temp_c"].as_f64())
        });
        e.ambient_pa = self
            .weather
            .as_ref()
            .and_then(|w| w["surface_pressure_pa"].as_f64())
            .filter(|p| (50_000.0..=110_000.0).contains(p));
        if e.ambient_c.is_some() || e.ambient_pa.is_some() {
            e.ambient_source = Some("fire record".into());
        }
        e
    }
    /// Whether the stored thrust curve measured the burn (not a lower bound
    /// from KG50 alone).
    fn thrust_trusted(&self) -> bool {
        self.impulse_ns.is_some_and(|i| i > 0.0)
            && !self
                .quality_flags
                .iter()
                .any(|f| f.code == "kg1000_no_load")
    }
    fn usable(&self) -> bool {
        self.review.status == "accepted"
            && !self.review.exclude_from_fit
            && !self.simulated
            && self.burn_detected()
            && self.fill_kg.is_some_and(|m| m > 0.0)
    }
    /// Whether the record shows a burn: a total impulse of at least
    /// [`MIN_BURN_IMPULSE_NS`] and, when the peak is known, a peak thrust of
    /// at least [`MIN_BURN_PEAK_N`].
    pub(crate) fn burn_detected(&self) -> bool {
        self.impulse_ns.is_some_and(|i| i >= MIN_BURN_IMPULSE_NS)
            && self.peak_thrust_n.is_none_or(|p| p >= MIN_BURN_PEAK_N)
    }
    /// The ignition time: the stored one, else the one in a burn-report
    /// record's id (`YYYY-MM-DD_HHMMSS_kind`, UTC, whole seconds).
    pub(crate) fn fire_ms(&self) -> Option<i64> {
        self.ignition_ms.or_else(|| {
            if self.source != "burn_report" {
                return None;
            }
            let b = self.id.as_bytes();
            let num = |r: std::ops::Range<usize>| -> Option<i64> {
                std::str::from_utf8(b.get(r)?).ok()?.parse().ok()
            };
            if b.get(10) != Some(&b'_') {
                return None;
            }
            let date = time::Date::from_calendar_date(
                i32::try_from(num(0..4)?).ok()?,
                time::Month::try_from(u8::try_from(num(5..7)?).ok()?).ok()?,
                u8::try_from(num(8..10)?).ok()?,
            )
            .ok()?;
            let t = time::Time::from_hms(
                u8::try_from(num(11..13)?).ok()?,
                u8::try_from(num(13..15)?).ok()?,
                u8::try_from(num(15..17)?).ok()?,
            )
            .ok()?;
            Some((date.with_time(t).assume_utc().unix_timestamp_nanos() / 1_000_000) as i64)
        })
    }
    /// A label the station generated (with a date or time in it) is served
    /// as the plain kind of record; an operator's own label is kept.
    fn plain_label(&mut self) {
        let generated = matches!(self.source.as_str(), "burn_report" | "seed")
            && (self.label.contains(" UTC") || self.label.starts_with("HITL run"));
        if generated || self.label.is_empty() {
            self.label = kind_label(self.simulated).into();
        }
    }
    /// The served fields: label, in_fit, burn_detected, environment, ignition
    /// time, status label and reason.
    fn serve(&mut self) {
        self.plain_label();
        self.ignition_ms = self.fire_ms();
        self.burn_detected = self.burn_detected();
        self.in_fit = self.usable();
        self.environment = self.conditions();
        self.status_label = listing::status_label(&self.review.status).into();
        self.reason = listing::reason(self);
    }
}

/// The least total impulse, N s, and peak thrust, N, that count as a burn.
pub(crate) const MIN_BURN_IMPULSE_NS: f64 = 100.0;
pub(crate) const MIN_BURN_PEAK_N: f64 = 50.0;
/// The reason the station gives when it rejects a record without a burn.
pub(crate) const NO_BURN_REASON: &str = "no burn detected";

/// The label of a fire record: never a mode name or a date (`ignition_ms` is the time).
pub(crate) fn kind_label(simulated: bool) -> &'static str {
    if simulated {
        "Simulated burn"
    } else {
        "Test fire"
    }
}

/// One accepted fire as the motor fit sees it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FitInput {
    pub id: String,
    pub label: String,
    /// The ignition, epoch ms in network time.
    pub fire_ms: Option<i64>,
    pub fill_kg: f64,
    pub tank_psi_at_ignition: Option<f64>,
    pub supercharge_psi: Option<f64>,
    pub ambient_c: Option<f64>,
    /// The N2O temperature at ignition and the ambient pressure (Pa, from the
    /// record's weather), for the learned condition dependence (docs/model-learning.md).
    pub tank_temp_c: Option<f64>,
    pub ambient_pa: Option<f64>,
    pub impulse_ns: f64,
    pub impulse_sigma_ns: f64,
    /// Thrust (t s, N) and tank pressure (t s, psig) from the ignition reference, for the hybrid motor fit.
    pub thrust: Vec<[f64; 2]>,
    pub tank: Vec<[f64; 2]>,
    pub grain: Option<String>,
    pub fuel_used_kg: Option<f64>,
    /// The detected phases (None when the detector found no transition).
    pub phases: Option<BurnPhases>,
}

impl FitInput {
    /// The fields the flight predictor's motor fit reads.
    pub(crate) fn record(&self) -> flight_predictor::hybrid_fit::FitInput {
        flight_predictor::hybrid_fit::FitInput {
            id: self.id.clone(),
            fill_kg: self.fill_kg,
            tank_psi_at_ignition: self.tank_psi_at_ignition,
            supercharge_psi: self.supercharge_psi,
            ambient_c: self.ambient_c,
            impulse_ns: self.impulse_ns,
            impulse_sigma_ns: self.impulse_sigma_ns,
            thrust: self.thrust.clone(),
            tank: self.tank.clone(),
            grain: self.grain.clone(),
            fuel_used_kg: self.fuel_used_kg,
        }
    }
}

/// The accepted fires as the motor fit reads them.
pub(crate) fn fit_records(inputs: &[FitInput]) -> Vec<flight_predictor::hybrid_fit::FitInput> {
    inputs.iter().map(FitInput::record).collect()
}

pub(crate) fn data_dir(state: &AppState) -> PathBuf {
    crate::recording_export::directory(state)
}

fn archive_dir(data: &Path) -> PathBuf {
    data.join(DIR)
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("partial");
    std::fs::write(&tmp, bytes)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(tmp, path)
}

fn save_record(data: &Path, record: &FireRecord, curve: Option<&str>) -> std::io::Result<()> {
    save_record_with_traces(data, record, curve, None, None)
}

fn save_record_with_traces(
    data: &Path,
    record: &FireRecord,
    curve: Option<&str>,
    tank: Option<&str>,
    chamber: Option<&str>,
) -> std::io::Result<()> {
    let folder = archive_dir(data).join(&record.id);
    std::fs::create_dir_all(&folder)?;
    if let Some(curve) = curve {
        write_atomic(&folder.join(CURVE_FILE), curve.as_bytes())?;
        crate::recording_preview::fire_saved(&folder);
    }
    if let Some(tank) = tank {
        write_atomic(&folder.join(TANK_FILE), tank.as_bytes())?;
    }
    if let Some(chamber) = chamber {
        write_atomic(&folder.join(CHAMBER_FILE), chamber.as_bytes())?;
    }
    let mut stored = record.clone();
    stored.in_fit = false;
    stored.environment = Environment::default();
    stored.status_label.clear();
    stored.reason.clear();
    write_atomic(
        &folder.join(RECORD_FILE),
        &serde_json::to_vec_pretty(&stored).unwrap_or_default(),
    )?;
    // The Simulator's Compare and Refine lists re-read the fires.
    crate::sim_progress::bump(crate::sim_progress::List::Recordings);
    Ok(())
}

fn read_record(folder: &Path) -> Option<FireRecord> {
    serde_json::from_slice(&std::fs::read(folder.join(RECORD_FILE)).ok()?).ok()
}

/// A record whose burn report's capture came from hardware is real, though
/// it was saved simulated: records ingested before the station stopped
/// treating HITL as simulation were marked simulated (and kept out of the
/// fit) in HITL mode. An unreviewed one also leaves the default exclusion
/// that came with the simulated mark, unless an over-range gap keeps it out.
/// The stored record changes only when the operator saves a review.
fn real_source(data: &Path, r: &mut FireRecord) {
    if !r.simulated
        || !r
            .burn_report_id
            .as_deref()
            .is_some_and(|id| crate::burn_report::report_capture_is_real(data, id))
    {
        return;
    }
    r.simulated = false;
    r.quality_flags.retain(|f| f.code != "simulated");
    if r.review.status == "pending"
        && !r
            .quality_flags
            .iter()
            .any(|f| f.code.ends_with("_over_range"))
    {
        r.review.exclude_from_fit = false;
    }
}

/// Every record, newest first, with `in_fit` filled in.
pub(crate) fn load_all(data: &Path) -> Vec<FireRecord> {
    let mut out: Vec<FireRecord> = std::fs::read_dir(archive_dir(data))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read_record(&e.path()))
        .collect();
    for r in &mut out {
        real_source(data, r);
        r.serve();
    }
    // Newest first: by ignition time where known, else by date.
    out.sort_by(|a, b| {
        b.date
            .get(..10)
            .cmp(&a.date.get(..10))
            .then(b.ignition_ms.cmp(&a.ignition_ms))
            .then(b.id.cmp(&a.id))
    });
    out
}

pub(crate) fn get(data: &Path, id: &str) -> Option<FireRecord> {
    if !safe_id(id) {
        return None;
    }
    let mut r = read_record(&archive_dir(data).join(id))?;
    real_source(data, &mut r);
    r.serve();
    Some(r)
}

pub(crate) fn curve(data: &Path, id: &str) -> Option<Vec<[f64; 2]>> {
    read_pairs(data, id, CURVE_FILE)
}

/// The fire's ox tank pressure trace (t s, psig), when the archive has one.
pub(crate) fn tank_curve(data: &Path, id: &str) -> Option<Vec<[f64; 2]>> {
    read_pairs(data, id, TANK_FILE)
}

/// The fire's chamber pressure trace (t s, psig), when the chamber PT read.
pub(crate) fn chamber_curve(data: &Path, id: &str) -> Option<Vec<[f64; 2]>> {
    read_pairs(data, id, CHAMBER_FILE)
}

/// Fills in what is derived from the stored traces: the burn phases when
/// missing or found by an older detector, the tank pressure maximum and the
/// chamber peak when missing. Returns whether anything changed.
fn derive(data: &Path, record: &mut FireRecord) -> bool {
    use crate::burn_report::phases::DETECTOR_VERSION;
    let tank = tank_curve(data, &record.id).unwrap_or_default();
    let chamber = chamber_curve(data, &record.id).unwrap_or_default();
    let mut changed = false;
    if record.tank_psi_max.is_none()
        && let Some(m) = tank
            .iter()
            .map(|p| p[1])
            .filter(|v| v.is_finite())
            .reduce(f64::max)
    {
        record.tank_psi_max = Some(m);
        changed = true;
    }
    if record.chamber_peak_psi.is_none()
        && let Some(m) = chamber
            .iter()
            .map(|p| p[1])
            .filter(|v| v.is_finite())
            .reduce(f64::max)
    {
        record.chamber_peak_psi = Some(m);
        changed = true;
    }
    if record
        .phases
        .as_ref()
        .is_none_or(|p| p.detector_version < DETECTOR_VERSION)
    {
        let thrust = if record.thrust_trusted() {
            curve(data, &record.id).unwrap_or_default()
        } else {
            Vec::new()
        };
        if !(thrust.is_empty() && tank.is_empty() && chamber.is_empty()) {
            record.phases = Some(crate::burn_report::detect_phases(
                &thrust, &tank, &chamber, true,
            ));
            changed = true;
        }
    }
    changed
}

/// Recomputes the derived data of every archived fire that needs it (a new
/// detector version, a record from before the phases). Reviews are kept.
pub(crate) fn refresh_derived(data: &Path) -> std::io::Result<usize> {
    let _guard = LOCK.lock().unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(archive_dir(data))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Some(mut record) = read_record(&entry.path()) else {
            continue;
        };
        if safe_id(&record.id) && derive(data, &mut record) {
            save_record(data, &record, None)?;
            n += 1;
        }
    }
    Ok(n)
}

fn read_pairs(data: &Path, id: &str, file: &str) -> Option<Vec<[f64; 2]>> {
    if !safe_id(id) {
        return None;
    }
    let text = std::fs::read_to_string(archive_dir(data).join(id).join(file)).ok()?;
    Some(
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.starts_with("t_s"))
            .filter_map(|l| {
                let (t, f) = l.split_once(',')?;
                Some([t.trim().parse().ok()?, f.trim().parse().ok()?])
            })
            .collect(),
    )
}

pub(crate) fn fit_inputs_in(data: &Path) -> Vec<FitInput> {
    load_all(data)
        .into_iter()
        .filter(FireRecord::usable)
        .map(|r| {
            let impulse = r.impulse_ns.unwrap_or(0.0);
            let thrust = curve(data, &r.id).unwrap_or_default();
            let tank = tank_curve(data, &r.id).unwrap_or_default();
            FitInput {
                thrust,
                tank,
                grain: r.grain.clone(),
                fuel_used_kg: r.fuel_used_kg,
                phases: r.phases.clone().filter(|p| p.transition_s.is_some()),
                fire_ms: r.ignition_ms,
                id: r.id,
                label: r.label,
                fill_kg: r.fill_kg.unwrap_or(0.0),
                tank_psi_at_ignition: r.tank_psi_at_ignition,
                supercharge_psi: r.supercharge_psi,
                ambient_c: r.ambient_c,
                tank_temp_c: r.tank_temp_c,
                ambient_pa: r
                    .weather
                    .as_ref()
                    .and_then(|w| w["surface_pressure_pa"].as_f64())
                    .filter(|p| (50_000.0..=110_000.0).contains(p)),
                impulse_ns: impulse,
                impulse_sigma_ns: r
                    .impulse_sigma_ns
                    .filter(|s| *s > 0.0)
                    .unwrap_or(0.1 * impulse),
            }
        })
        .collect()
}

/// Accepted, not excluded, not simulated fires for the motor fit.
pub(crate) fn fit_inputs(state: &AppState) -> Vec<FitInput> {
    fit_inputs_in(&data_dir(state))
}

// ------------------------------------------------------------------ seeds

struct Seed {
    id: &'static str,
    record: &'static str,
    curve: Option<&'static str>,
    tank: Option<&'static str>,
    chamber: Option<&'static str>,
}

const SEEDS: &[Seed] = &[
    Seed {
        id: "2026-11-16_static_fire",
        record: include_str!("../config/fire_archive_seed/2026-11-16_static_fire/fire.json"),
        curve: Some(include_str!(
            "../config/fire_archive_seed/2026-11-16_static_fire/thrust.csv"
        )),
        tank: Some(include_str!(
            "../config/fire_archive_seed/2026-11-16_static_fire/tank.csv"
        )),
        chamber: None,
    },
    Seed {
        id: "2026-10-31_static_fire",
        record: include_str!("../config/fire_archive_seed/2026-10-31_static_fire/fire.json"),
        curve: None,
        tank: Some(include_str!(
            "../config/fire_archive_seed/2026-10-31_static_fire/tank.csv"
        )),
        chamber: Some(include_str!(
            "../config/fire_archive_seed/2026-10-31_static_fire/chamber.csv"
        )),
    },
];

/// Writes the shipped fires that are not in the archive yet (an operator's
/// review of a seed is never overwritten).
pub(crate) fn ensure_seeded(data: &Path) -> std::io::Result<usize> {
    let _guard = LOCK.lock().unwrap();
    let mut written = 0;
    for seed in SEEDS {
        // A seed an administrator deleted is not written back.
        if delete::id_deleted(data, seed.id) {
            continue;
        }
        if archive_dir(data).join(seed.id).join(RECORD_FILE).exists() {
            // A seed archived before its traces were shipped gets them (the record is left alone).
            for (trace, file) in [(seed.tank, TANK_FILE), (seed.chamber, CHAMBER_FILE)] {
                let path = archive_dir(data).join(seed.id).join(file);
                if let Some(trace) = trace
                    && !path.exists()
                {
                    write_atomic(&path, trace.as_bytes())?;
                }
            }
            // A seed archived before the seeds carried their ignition time or their grain gets
            // it (an unset grain is the motor file's default, which is not what the seed burned).
            let folder = archive_dir(data).join(seed.id);
            if let (Some(mut stored), Ok(shipped)) = (
                read_record(&folder),
                serde_json::from_str::<FireRecord>(seed.record),
            ) {
                let mut changed = false;
                if stored.ignition_ms.is_none() && shipped.ignition_ms.is_some() {
                    stored.ignition_ms = shipped.ignition_ms;
                    changed = true;
                }
                if stored.grain.is_none() && shipped.grain.is_some() {
                    stored.grain = shipped.grain.clone();
                    changed = true;
                }
                // ... or before its marks of unreliable readings were shipped.
                if stored.unreliable_readings.is_empty() && !shipped.unreliable_readings.is_empty()
                {
                    stored.unreliable_readings = shipped.unreliable_readings.clone();
                    changed = true;
                }
                // A seed archived before a flag was shipped gets it (labels such as "load cells
                // unreliable"); its review is changed only by the review migrations (upgrade.rs).
                // A seed an administrator accepted gets none: the flag would say it has no weight
                // in the fit, which that review overruled.
                let accepted_by_admin =
                    stored.review.status == "accepted" && upgrade::by_administrator(&stored.review);
                for flag in shipped.quality_flags.iter().filter(|_| !accepted_by_admin) {
                    if !stored.quality_flags.iter().any(|f| f.code == flag.code) {
                        stored.quality_flags.push(flag.clone());
                        changed = true;
                    }
                }
                if changed {
                    save_record(data, &stored, None)?;
                }
            }
            continue;
        }
        let record: FireRecord =
            serde_json::from_str(seed.record).map_err(std::io::Error::other)?;
        save_record_with_traces(data, &record, seed.curve, seed.tank, seed.chamber)?;
        written += 1;
    }
    Ok(written)
}

/// The 2026-11-16 seed gets no weight in the motor fit (load cells unreliable). Tests of the fit itself use
/// this: the seeded archive with that fire accepted into the fit, as an administrator could do.
#[cfg(test)]
pub(crate) fn seed_with_the_1116_fire_in_the_fit(data: &Path) -> std::io::Result<()> {
    ensure_seeded(data)?;
    let mut r = read_record(&archive_dir(data).join("2026-11-16_static_fire"))
        .ok_or_else(|| std::io::Error::other("no 2026-11-16 seed"))?;
    r.review.status = "accepted".into();
    r.review.exclude_from_fit = false;
    r.review.reason.clear();
    save_record(data, &r, None)
}

/// The archive's marks of unreliable readings (records with an ignition
/// time), for the burn reports (`burn_report/marks.rs`).
pub(crate) fn marks(data: &Path) -> Vec<crate::burn_report::marks::FireMarks> {
    let records = std::fs::read_dir(archive_dir(data))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read_record(&e.path()));
    fire_marks(records)
}

/// The marks the shipped seeds carry (the burn evidence tool, which runs
/// without a station's archive).
#[cfg(test)]
pub(crate) fn shipped_marks() -> Vec<crate::burn_report::marks::FireMarks> {
    fire_marks(
        SEEDS
            .iter()
            .filter_map(|s| serde_json::from_str(s.record).ok()),
    )
}

fn fire_marks(
    records: impl Iterator<Item = FireRecord>,
) -> Vec<crate::burn_report::marks::FireMarks> {
    records
        .filter(|r| !r.unreliable_readings.is_empty())
        .filter_map(|r| {
            Some(crate::burn_report::marks::FireMarks {
                ignition_ms: r.ignition_ms?,
                fire_id: r.id,
                readings: r.unreliable_readings,
            })
        })
        .collect()
}

/// Called once at start, beside the other persisted settings.
pub(crate) fn load_persisted(state: &AppState) {
    match ensure_seeded(&data_dir(state)) {
        Ok(0) => {}
        Ok(n) => log::info!("fire archive: {n} seed fire(s) added"),
        Err(error) => log::warn!("fire archive seeds were not written: {error}"),
    }
    match refresh_derived(&data_dir(state)) {
        Ok(0) => {}
        Ok(n) => log::info!("fire archive: burn phases recomputed for {n} fire(s)"),
        Err(error) => log::warn!("fire archive: derived data not refreshed: {error}"),
    }
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match upgrade::run(&data_dir(state), now) {
        Ok(changed) => {
            for text in changed {
                log::info!("{text}");
                crate::web::persist_message_db_only(state, text);
            }
        }
        Err(error) => log::warn!("fire archive: reviews not upgraded: {error}"),
    }
}

// ------------------------------------------------------------------ ingest

fn utc_date(ms: i64) -> (String, String) {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    (
        format!("{:04}-{:02}-{:02}", t.year(), u8::from(t.month()), t.day()),
        format!("{:02}{:02}{:02}", t.hour(), t.minute(), t.second()),
    )
}

/// A burn report was saved: create or update its pending record. Returns the
/// record id.
pub(crate) fn ingest(
    data: &Path,
    report: &BurnReport,
    manifest: &crate::recording_store::Manifest,
    applied_plan: Option<serde_json::Value>,
    supercharge_psi: Option<f64>,
) -> Result<String, String> {
    let _guard = LOCK.lock().unwrap();
    if delete::burn_report_deleted(data, &report.id) {
        return Err(format!(
            "the record of burn report {} was deleted by an administrator; not added again",
            report.id
        ));
    }
    let existing = load_all(data)
        .into_iter()
        .find(|r| r.burn_report_id.as_deref() == Some(report.id.as_str()));
    let (date, hms) = utc_date(report.ignition_ms);
    let mut record = existing.unwrap_or_else(|| FireRecord {
        id: format!("{date}_{hms}_{}", manifest.event_type.id()),
        label: kind_label(report.simulated).into(),
        date: date.clone(),
        source: "burn_report".into(),
        burn_report_id: Some(report.id.clone()),
        simulated: report.simulated,
        review: Review {
            status: "pending".into(),
            // An over-range thrust gap leaves only a lower-bound impulse (the
            // report's `*_over_range` quality flag says where): kept out of
            // the motor fit until the operator reviews it.
            exclude_from_fit: report.simulated || report.impulse_lower_bound,
            ..Default::default()
        },
        supercharge_psi,
        ..Default::default()
    });
    record.capture_id = report.capture_id.clone();
    record.ignition_ms = Some(report.ignition_ms);
    record.fill_kg = report.fill_at_ignition_kg;
    record.fill_after_kg = report.fill_after_kg;
    record.tank_psi_at_ignition = report.tank_psi_at_ignition;
    record.impulse_ns = Some(report.total_impulse_ns);
    record.impulse_sigma_ns = Some(report.impulse_sigma_ns);
    record.burn_time_s = Some(report.burn_time_s);
    record.peak_thrust_n = Some(report.peak_thrust_n);
    record.chamber_valid = report.chamber.as_ref().is_some_and(|c| c.valid);
    record.chamber_peak_psi = report
        .chamber
        .as_ref()
        .filter(|c| c.valid)
        .map(|c| c.peak_psi);
    record.tank_psi_max = report.tank_psi_max;
    record.phases = report.phases.clone();
    record.channels = report.channels.clone();
    record.gap_overlaps_burn = report.channels.iter().any(|c| c.gap_overlaps_burn);
    record.result = manifest.result.clone();
    record.quality_flags = report.quality_flags.clone();
    record.simulated = report.simulated;
    auto_review_burn(&mut record, report.created_ms);
    if let Some(plan) = applied_plan {
        if record.ambient_c.is_none() {
            record.ambient_c = plan
                .pointer("/plan/weather/surface_temp_c")
                .or_else(|| plan.pointer("/weather/surface_temp_c"))
                .and_then(|v| v.as_f64());
        }
        if record.weather.is_none() {
            record.weather = plan
                .pointer("/plan/weather")
                .or_else(|| plan.pointer("/weather"))
                .cloned();
        }
        record.applied_plan = Some(plan);
    }
    if !safe_id(&record.id) {
        return Err(format!("bad fire id {}", record.id));
    }
    let tank = (!report.tank_curve.is_empty()).then(|| {
        let mut csv = String::from("t_s,tank_psig\n");
        for [t, p] in &report.tank_curve {
            csv.push_str(&format!("{t:.2},{p:.1}\n"));
        }
        csv
    });
    let chamber = (!report.chamber_curve.is_empty()).then(|| {
        let mut csv = String::from("t_s,chamber_psig\n");
        for [t, p] in &report.chamber_curve {
            csv.push_str(&format!("{t:.2},{p:.1}\n"));
        }
        csv
    });
    save_record_with_traces(
        data,
        &record,
        Some(&crate::burn_report::curve_csv(&report.curve)),
        tank.as_deref(),
        chamber.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    if let Some(csv) = &report.samples_csv {
        write_atomic(
            &archive_dir(data).join(&record.id).join(SAMPLES_FILE),
            csv.as_bytes(),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(record.id)
}

/// The fire's merged samples CSV, when the archive has one.
pub(crate) fn samples(data: &Path, id: &str) -> Option<String> {
    if !safe_id(id) {
        return None;
    }
    std::fs::read_to_string(archive_dir(data).join(id).join(SAMPLES_FILE)).ok()
}

// ------------------------------------------------------------------ review

/// A pending record without a burn is rejected by the station ("no burn
/// detected"); one the station rejected so that shows a burn after a
/// recompute is pending again. An administrator's review is never changed.
/// Returns whether the record changed.
pub(crate) fn auto_review_burn(record: &mut FireRecord, now_ms: i64) -> bool {
    let by_station = record.review.reviewed_by.as_deref() == Some(STATION_REVIEWER);
    if record.review.status == "pending" && !record.burn_detected() {
        record.review.status = "rejected".into();
        record.review.reason = NO_BURN_REASON.into();
        record.review.reviewed_by = Some(STATION_REVIEWER.into());
        record.review.reviewed_ms = Some(now_ms);
        return true;
    }
    if by_station
        && record.review.status == "rejected"
        && record.review.reason == NO_BURN_REASON
        && record.burn_detected()
    {
        record.review.status = "pending".into();
        record.review.reason.clear();
        record.review.reviewed_by = None;
        record.review.reviewed_ms = None;
        return true;
    }
    false
}

/// Who a review the station made itself names.
pub(crate) const STATION_REVIEWER: &str = "station";

/// An administrator's accept or reject, with its reason.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewBody {
    /// `accepted`, `rejected` or `pending`.
    pub status: String,
    #[serde(default)]
    pub reason: String,
}

/// Sets a record's review state and reason (the review route). Accepting a
/// record also clears its exclusion; rejecting sets it. A simulated record or
/// one without a burn cannot be accepted.
pub(crate) fn review(
    data: &Path,
    id: &str,
    body: ReviewBody,
    actor: &str,
    now_ms: i64,
) -> Result<(FireRecord, String), (StatusCode, String)> {
    let _guard = LOCK.lock().unwrap();
    let mut record = get(data, id).ok_or((StatusCode::NOT_FOUND, "No such fire.".to_string()))?;
    let bad = |e: &str| (StatusCode::BAD_REQUEST, e.to_string());
    if !matches!(body.status.as_str(), "pending" | "accepted" | "rejected") {
        return Err(bad("status must be accepted, rejected or pending"));
    }
    if body.status == "accepted" && record.simulated {
        return Err(bad(
            "A simulated burn cannot be accepted as a fire (its data came from simulated firmware or the flight sim).",
        ));
    }
    if body.status == "accepted" && !record.burn_detected() {
        return Err(bad(
            "This record shows no burn and cannot be accepted as a fire.",
        ));
    }
    let before = record.review.status.clone();
    record.review.status = body.status.clone();
    record.review.exclude_from_fit = body.status == "rejected";
    record.review.reason = body.reason.chars().take(1000).collect();
    record.review.reviewed_by = Some(actor.to_owned());
    record.review.reviewed_ms = Some(now_ms);
    save_record(data, &record, None)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    record.serve();
    let text = format!(
        "Fire archive {} reviewed by {actor}: {before}→{}{}.",
        record.id,
        record.review.status,
        if record.review.reason.is_empty() {
            String::new()
        } else {
            format!(" ({})", record.review.reason)
        }
    );
    Ok((record, text))
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Patch {
    pub status: Option<String>,
    pub exclude_from_fit: Option<bool>,
    pub notes: Option<String>,
    pub label: Option<String>,
    pub fill_kg: Option<f64>,
    pub ambient_c: Option<f64>,
    pub tank_psi_at_ignition: Option<f64>,
    pub supercharge_psi: Option<f64>,
    pub fuel_used_kg: Option<f64>,
    pub grain: Option<String>,
}

fn finite(v: Option<f64>, name: &str) -> Result<(), String> {
    match v {
        Some(x) if !x.is_finite() => Err(format!("{name} must be a finite number")),
        _ => Ok(()),
    }
}

pub(crate) fn apply_patch(
    data: &Path,
    id: &str,
    patch: Patch,
    actor: &str,
    now_ms: i64,
) -> Result<(FireRecord, String), (StatusCode, String)> {
    let _guard = LOCK.lock().unwrap();
    let mut record = get(data, id).ok_or((StatusCode::NOT_FOUND, "No such fire.".to_string()))?;
    let bad = |e: String| (StatusCode::BAD_REQUEST, e);
    for (v, n) in [
        (patch.fill_kg, "fill_kg"),
        (patch.ambient_c, "ambient_c"),
        (patch.tank_psi_at_ignition, "tank_psi_at_ignition"),
        (patch.supercharge_psi, "supercharge_psi"),
        (patch.fuel_used_kg, "fuel_used_kg"),
    ] {
        finite(v, n).map_err(bad)?;
    }
    // The grain names are the motor model's: without its data files a new one cannot be checked.
    if let Some(g) = patch
        .grain
        .as_ref()
        .filter(|g| record.grain.as_ref() != Some(g))
    {
        let model = crate::apogee_planner::hybrid::loaded().map_err(|why| {
            (
                StatusCode::CONFLICT,
                format!("The grain was not changed. {why}"),
            )
        })?;
        if !model.has_grain(g) {
            return Err(bad(format!(
                "unknown grain {g} (see the grains of hybrid_motor.json, docs/motor-data.md)"
            )));
        }
    }
    let mut changes = Vec::new();
    if let Some(status) = patch.status {
        if !matches!(status.as_str(), "pending" | "accepted" | "rejected") {
            return Err(bad("status must be pending, accepted or rejected".into()));
        }
        changes.push(format!("status {}→{status}", record.review.status));
        record.review.status = status;
    }
    if let Some(x) = patch.exclude_from_fit {
        changes.push(format!("exclude_from_fit {x}"));
        record.review.exclude_from_fit = x;
    }
    if let Some(n) = patch.notes {
        record.review.notes = n.chars().take(4000).collect();
        changes.push("notes".into());
    }
    if let Some(l) = patch.label {
        record.label = l.chars().take(200).collect();
        changes.push("label".into());
    }
    let mut set = |field: &mut Option<f64>, v: Option<f64>, name: &str| {
        if let Some(v) = v {
            changes.push(format!("{name} {v}"));
            *field = Some(v);
        }
    };
    set(&mut record.fill_kg, patch.fill_kg, "fill_kg");
    set(&mut record.ambient_c, patch.ambient_c, "ambient_c");
    set(
        &mut record.tank_psi_at_ignition,
        patch.tank_psi_at_ignition,
        "tank_psi_at_ignition",
    );
    set(
        &mut record.supercharge_psi,
        patch.supercharge_psi,
        "supercharge_psi",
    );
    set(&mut record.fuel_used_kg, patch.fuel_used_kg, "fuel_used_kg");
    if let Some(g) = patch.grain {
        changes.push(format!("grain {g}"));
        record.grain = Some(g);
    }
    record.review.reviewed_by = Some(actor.to_owned());
    record.review.reviewed_ms = Some(now_ms);
    save_record(data, &record, None)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    record.serve();
    let text = format!(
        "Fire archive {} reviewed by {actor}: {}.",
        record.id,
        changes.join(", ")
    );
    Ok((record, text))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Import {
    pub label: String,
    pub date: String,
    #[serde(default)]
    pub id: Option<String>,
    pub fill_kg: f64,
    pub impulse_ns: f64,
    #[serde(default)]
    pub impulse_sigma_ns: Option<f64>,
    #[serde(default)]
    pub fill_before_kg: Option<f64>,
    #[serde(default)]
    pub fill_after_kg: Option<f64>,
    #[serde(default)]
    pub tank_psi_at_ignition: Option<f64>,
    #[serde(default)]
    pub tank_temp_c: Option<f64>,
    #[serde(default)]
    pub supercharge_psi: Option<f64>,
    #[serde(default)]
    pub ambient_c: Option<f64>,
    #[serde(default)]
    pub weather: Option<serde_json::Value>,
    #[serde(default)]
    pub burn_time_s: Option<f64>,
    #[serde(default)]
    pub peak_thrust_n: Option<f64>,
    #[serde(default)]
    pub chamber_valid: bool,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub curve: Vec<[f64; 2]>,
}

pub(crate) fn import(
    data: &Path,
    body: Import,
    actor: &str,
    now_ms: i64,
) -> Result<FireRecord, (StatusCode, String)> {
    let bad = |e: &str| (StatusCode::BAD_REQUEST, e.to_string());
    let date_ok = body.date.len() == 10
        && body.date.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    if !date_ok {
        return Err(bad("date must be YYYY-MM-DD"));
    }
    if !(body.fill_kg.is_finite()
        && body.fill_kg > 0.0
        && body.impulse_ns.is_finite()
        && body.impulse_ns > 0.0)
    {
        return Err(bad("fill_kg and impulse_ns must be positive numbers"));
    }
    if body
        .curve
        .iter()
        .any(|[t, f]| !t.is_finite() || !f.is_finite())
    {
        return Err(bad("curve values must be finite"));
    }
    let slug: String = body
        .label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let id = body
        .id
        .clone()
        .unwrap_or_else(|| format!("{}_{slug}", body.date));
    if !safe_id(&id) {
        return Err(bad("id may hold only letters, digits, '-' and '_'"));
    }
    let _guard = LOCK.lock().unwrap();
    if archive_dir(data).join(&id).exists() {
        return Err((
            StatusCode::CONFLICT,
            format!("A fire with id {id} already exists."),
        ));
    }
    let record = FireRecord {
        id,
        label: body.label,
        date: body.date,
        source: "import".into(),
        fill_kg: Some(body.fill_kg),
        fill_before_kg: body.fill_before_kg,
        fill_after_kg: body.fill_after_kg,
        tank_psi_at_ignition: body.tank_psi_at_ignition,
        tank_temp_c: body.tank_temp_c,
        supercharge_psi: body.supercharge_psi,
        ambient_c: body.ambient_c,
        weather: body.weather,
        impulse_ns: Some(body.impulse_ns),
        impulse_sigma_ns: body.impulse_sigma_ns,
        burn_time_s: body.burn_time_s,
        peak_thrust_n: body.peak_thrust_n,
        chamber_valid: body.chamber_valid,
        result: body.result,
        review: Review {
            status: "pending".into(),
            notes: body.notes,
            reviewed_by: Some(actor.into()),
            reviewed_ms: Some(now_ms),
            ..Default::default()
        },
        ..Default::default()
    };
    let csv = (!body.curve.is_empty()).then(|| crate::burn_report::curve_csv(&body.curve));
    save_record(data, &record, csv.as_deref())
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(record)
}

// ------------------------------------------------------------------ routes

fn error(status: StatusCode, text: impl Into<String>) -> Response {
    (status, Json(json!({"error": text.into()}))).into_response()
}

/// `GET /api/fire_archive` query: `include_no_burn=1` lists the records
/// without a burn too (audit).
#[derive(Deserialize, Default)]
#[serde(default)]
struct ListQuery {
    include_no_burn: Option<String>,
}

async fn get_list(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ListQuery>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let include_no_burn = query
        .include_no_burn
        .as_deref()
        .is_some_and(|v| matches!(v, "1" | "true" | "yes"));
    let data = data_dir(&state);
    let fires = tokio::task::spawn_blocking(move || {
        // Each record with its small thrust chart (`recording_preview`, cached).
        listing::served(&data, include_no_burn)
            .into_iter()
            .map(|mut row| {
                if let Some(id) = row["id"].as_str().map(str::to_owned) {
                    row["preview"] = crate::recording_preview::fire(&archive_dir(&data).join(&id));
                }
                row
            })
            .collect::<Vec<serde_json::Value>>()
    })
    .await
    .unwrap_or_default();
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({ "fires": fires })),
    )
        .into_response()
}

async fn get_thrust(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let data = data_dir(&state);
    match tokio::task::spawn_blocking(move || {
        curve(&data, &id).map(|c| {
            (
                c,
                tank_curve(&data, &id).unwrap_or_default(),
                get(&data, &id).map(|r| r.channels).unwrap_or_default(),
            )
        })
    })
    .await
    .ok()
    .flatten()
    {
        Some(c) => Json(json!({ "curve": c.0, "tank": c.1, "channels": c.2 })).into_response(),
        None => error(StatusCode::NOT_FOUND, "No thrust curve for that fire."),
    }
}

#[derive(Deserialize)]
struct SamplesQuery {
    /// Thin to the first sample per channel in each bucket of this many ms
    /// (gap edges kept); full rate when absent.
    every_ms: Option<i64>,
}

/// The fire's merged samples at full rate with provenance (CSV), or thinned
/// for plotting with `?every_ms=`.
async fn get_samples(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    axum::extract::Query(query): axum::extract::Query<SamplesQuery>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let data = data_dir(&state);
    let every = query.every_ms.unwrap_or(0).clamp(0, 60_000);
    let name = format!("{id}_samples.csv");
    match tokio::task::spawn_blocking(move || {
        samples(&data, &id).map(|csv| crate::burn_report::channels::thin_csv(&csv, every))
    })
    .await
    .ok()
    .flatten()
    {
        Some(csv) => (
            [
                (axum::http::header::CONTENT_TYPE, "text/csv".to_owned()),
                (
                    axum::http::header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{name}\""),
                ),
            ],
            csv,
        )
            .into_response(),
        None => error(StatusCode::NOT_FOUND, "No merged samples for that fire."),
    }
}

/// Reviewing a fire is a settings change: an administrator's, with no
/// Actions unlock and no command sent.
async fn reviewer(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<crate::auth::AuthPrincipal, Response> {
    let principal = crate::web::authorize_headers(state, headers, Permission::ViewData).await?;
    if principal.anonymous || !principal.is_admin() {
        return Err(error(
            StatusCode::FORBIDDEN,
            "Reviewing fires needs settings permission (an administrator).",
        ));
    }
    Ok(principal)
}

async fn post_review(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal = match reviewer(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let parsed: ReviewBody = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("Bad review: {e}")),
    };
    let actor = principal.username.clone().unwrap_or_default();
    let data = data_dir(&state);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match tokio::task::spawn_blocking(move || review(&data, &id, parsed, &actor, now)).await {
        Ok(Ok((record, text))) => {
            log::info!("{text}");
            crate::web::persist_message_db_only(&state, text);
            Json(record).into_response()
        }
        Ok(Err((status, text))) => error(status, text),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Review failed."),
    }
}

async fn patch_fire(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Response {
    let principal = match reviewer(&state, &headers).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let patch: Patch = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("Bad review: {e}")),
    };
    let actor = principal.username.clone().unwrap_or_default();
    let data = data_dir(&state);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match tokio::task::spawn_blocking(move || apply_patch(&data, &id, patch, &actor, now)).await {
        Ok(Ok((record, text))) => {
            log::info!("{text}");
            crate::web::persist_message_db_only(&state, text);
            Json(record).into_response()
        }
        Ok(Err((status, text))) => error(status, text),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Review failed."),
    }
}

async fn post_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(response) => return response,
        };
    if principal.anonymous || !principal.is_admin() {
        return error(
            StatusCode::FORBIDDEN,
            "Only an administrator may import fires.",
        );
    }
    let parsed: Import = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("Bad fire record: {e}")),
    };
    let actor = principal.username.clone().unwrap_or_default();
    let data = data_dir(&state);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let actor_log = actor.clone();
    match tokio::task::spawn_blocking(move || import(&data, parsed, &actor, now)).await {
        Ok(Ok(record)) => {
            crate::web::persist_message_db_only(
                &state,
                format!("Fire archive {} imported by {actor_log}.", record.id),
            );
            (StatusCode::CREATED, Json(record)).into_response()
        }
        Ok(Err((status, text))) => error(status, text),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Import failed."),
    }
}

pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/fire_archive", axum::routing::get(get_list))
        .route("/api/fire_archive/import", axum::routing::post(post_import))
        .route("/api/fire_archive/{id}", axum::routing::patch(patch_fire))
        .route(
            "/api/fire_archive/{id}/review",
            axum::routing::post(post_review),
        )
        .route(
            "/api/fire_archive/{id}/thrust",
            axum::routing::get(get_thrust),
        )
        .route(
            "/api/fire_archive/{id}/samples",
            axum::routing::get(get_samples),
        )
}

pub(crate) mod delete;
pub(crate) mod listing;
pub(crate) mod upgrade;

#[cfg(test)]
mod listing_tests;
#[cfg(test)]
mod review_tests;
#[cfg(test)]
pub(crate) mod tests;
